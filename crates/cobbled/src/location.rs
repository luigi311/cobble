//! Location acquisition: desktop Location portal → IP geolocation with DB cache.
//!
//! * **Location portal**: asks the desktop for a city-level location with the
//!   user's permission.
//! * **ifconfig.me**: gets the current public IP address.
//! * **ipapi.co** (free HTTPS API): city-level IP geolocation, cached in the
//!   database to avoid rate limits.
//! * **Nominatim** (OpenStreetMap): reverse geocodes coordinates to a city name.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tracing::debug;
use zbus::{OwnedObjectPath, OwnedVariant, Variant};

use crate::http;
use cobble_db::{AppDb, IpLocation};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const LOCATION_IFACE: &str = "org.freedesktop.portal.Location";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const SESSION_IFACE: &str = "org.freedesktop.portal.Session";
/// `XdpLocationAccuracy::City` in `org.freedesktop.portal.Location`.
const ACCURACY_CITY: u32 = 2;

/// Get coordinates and a human-readable city name.
///
/// Tries the desktop Location portal first. Falls back to IP-based geolocation
/// (cached in the database, fetched from ipapi.co only if not already cached
/// for the current IP).
pub async fn get_location(db: Option<Arc<Mutex<AppDb>>>) -> anyhow::Result<(f64, f64, String)> {
    match try_location_portal().await {
        Ok(location) => return Ok(location),
        Err(e) => debug!("Location portal unavailable ({e}); falling back to IP geolocation"),
    }
    try_ip_geolocation(db).await
}

async fn try_location_portal() -> anyhow::Result<(f64, f64, String)> {
    let conn = zbus::Connection::session()
        .await
        .map_err(|e| anyhow::anyhow!("Location portal D-Bus session: {e}"))?;
    let sender = conn
        .unique_name()
        .ok_or_else(|| anyhow::anyhow!("Location portal: missing unique bus name"))?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");

    let location_proxy = zbus::Proxy::new(&conn, PORTAL_BUS, PORTAL_PATH, LOCATION_IFACE)
        .await
        .map_err(|e| anyhow::anyhow!("Location portal: {e}"))?;

    let session_token = format!("cobble_loc_sess_{}", fastrand::u64(..));
    let mut create_opts: HashMap<&str, Variant<'_>> = HashMap::new();
    create_opts.insert("session_handle_token", Variant::from(session_token.as_str()));
    create_opts.insert("accuracy", Variant::from(ACCURACY_CITY));

    let session_path: OwnedObjectPath = location_proxy
        .call("CreateSession", &(create_opts,))
        .await
        .map_err(|e| anyhow::anyhow!("Location portal CreateSession: {e}"))?;

    let location = async {
        let mut updates = location_proxy
            .receive_signal("LocationUpdated")
            .await
            .map_err(|e| anyhow::anyhow!("Location portal LocationUpdated: {e}"))?;

        let handle_token = format!("cobble_loc_req_{}", fastrand::u64(..));
        let request_path =
            format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_token}");
        let request_proxy = zbus::Proxy::new(&conn, PORTAL_BUS, request_path, REQUEST_IFACE)
            .await
            .map_err(|e| anyhow::anyhow!("Location portal Request proxy: {e}"))?;
        let mut response_stream = request_proxy
            .receive_signal("Response")
            .await
            .map_err(|e| anyhow::anyhow!("Location portal Request Response: {e}"))?;

        let mut start_opts: HashMap<&str, Variant<'_>> = HashMap::new();
        start_opts.insert("handle_token", Variant::from(handle_token.as_str()));

        // Poll Start and LocationUpdated together so an immediate update cannot race
        // with signal subscription. A generous timeout leaves time for a first-run
        // permission prompt without holding up the IP fallback indefinitely.
        tokio::time::timeout(Duration::from_secs(30), async {
            let (_, coords) = tokio::try_join!(
                async {
                    let _: OwnedObjectPath = location_proxy
                        .call("Start", &(session_path.as_ref(), "", start_opts))
                        .await
                        .map_err(|e| anyhow::anyhow!("Location portal Start: {e}"))?;
                    let msg = response_stream
                        .next()
                        .await
                        .ok_or_else(|| anyhow::anyhow!("Location portal response stream ended"))?;
                    let (code, _results): (u32, HashMap<String, OwnedVariant>) = msg
                        .body()
                        .deserialize()
                        .map_err(|e| anyhow::anyhow!("Location portal response decode: {e}"))?;
                    if code != 0 {
                        return Err(anyhow::anyhow!(
                            "Location portal permission denied (response {code})"
                        ));
                    }
                    Ok::<(), anyhow::Error>(())
                },
                async {
                    while let Some(msg) = updates.next().await {
                        let (path, data): (OwnedObjectPath, HashMap<String, OwnedVariant>) = msg
                            .body()
                            .deserialize()
                            .map_err(|e| anyhow::anyhow!("Location portal update decode: {e}"))?;
                        if path != session_path {
                            continue;
                        }
                        let lat: f64 = data
                            .get("Latitude")
                            .and_then(|v| f64::try_from(v).ok())
                            .ok_or_else(|| anyhow::anyhow!("Location portal missing Latitude"))?;
                        let lon: f64 = data
                            .get("Longitude")
                            .and_then(|v| f64::try_from(v).ok())
                            .ok_or_else(|| anyhow::anyhow!("Location portal missing Longitude"))?;
                        return Ok::<(f64, f64), anyhow::Error>((lat, lon));
                    }
                    Err(anyhow::anyhow!("Location portal update stream ended"))
                }
            )?;
            Ok::<_, anyhow::Error>(coords)
        })
        .await
        .map_err(|_| anyhow::anyhow!("Location portal update timed out"))?
    }
    .await;

    if let Ok(session_proxy) =
        zbus::Proxy::new(&conn, PORTAL_BUS, session_path.as_ref(), SESSION_IFACE).await
        && let Err(e) = session_proxy.call::<_, _, ()>("Close", &()).await
    {
        debug!("Location portal session close failed: {e}");
    }

    let (lat, lon) = location?;
    let name = reverse_geocode(lat, lon).await?;
    Ok((lat, lon, name))
}

// ── IP geolocation (with DB cache) ──────────────────────────────────────

async fn try_ip_geolocation(db: Option<Arc<Mutex<AppDb>>>) -> anyhow::Result<(f64, f64, String)> {
    // 1. Get current public IP.  ifconfig.me/ip returns bare-IP plaintext;
    // the root path now returns an HTML page since mid-2026.
    let ip = match http::http_get_text("https://ifconfig.me/ip").await {
        Ok(ip) if looks_like_ip(&ip) => ip,
        Ok(raw) => {
            debug!("ifconfig.me returned non-IP response ({raw:?}); using ipapi directly");
            return fetch_ipapi_and_build().await;
        }
        Err(_) => {
            // Can't get IP — fall back to uncached ipapi if DB is available,
            // or just call ipapi directly.
            return fetch_ipapi_and_build().await;
        }
    };

    // 2. Check the database cache.
    if let Some(ref db) = db
        && let Some(loc) = db.lock().unwrap().lookup_ip_location(&ip)
    {
        let name = location_name(&loc.city);
        debug!("weather: cached IP location ({name})");
        return Ok((loc.latitude, loc.longitude, name));
    }

    // 3. Not cached — fetch from ipapi.co.
    debug!("weather: IP location not cached; querying ipapi.co");
    let (lat, lon, city, region) = fetch_ipapi_raw().await?;
    let name = location_name(&city);

    // 4. Store in cache if DB is available.
    if let Some(ref db) = db {
        let loc = IpLocation {
            latitude: lat,
            longitude: lon,
            city,
            region,
        };
        if let Err(e) = db.lock().unwrap().store_ip_location(&ip, &loc) {
            tracing::warn!("weather: failed to cache IP location: {e}");
        }
    }

    Ok((lat, lon, name))
}

/// Fetch raw data from ipapi.co.  Returns (lat, lon, city, region).
async fn fetch_ipapi_raw() -> anyhow::Result<(f64, f64, String, String)> {
    let body = http::http_get("https://ipapi.co/json/").await?;
    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| anyhow::anyhow!("ipapi parse: {e}"))?;

    let lat = json["latitude"]
        .as_f64()
        .ok_or_else(|| anyhow::anyhow!("ipapi: missing latitude"))?;
    let lon = json["longitude"]
        .as_f64()
        .ok_or_else(|| anyhow::anyhow!("ipapi: missing longitude"))?;
    let city = json["city"].as_str().unwrap_or("").to_string();
    let region = json["region"].as_str().unwrap_or("").to_string();

    Ok((lat, lon, city, region))
}

/// Fetch from ipapi and build the location result directly (fallback when
/// we can't get our current IP).
async fn fetch_ipapi_and_build() -> anyhow::Result<(f64, f64, String)> {
    let (lat, lon, city, _) = fetch_ipapi_raw().await?;
    Ok((lat, lon, location_name(&city)))
}

// ── Helpers ─────────────────────────────────────────────────────────────

fn location_name(city: &str) -> String {
    if city.is_empty() {
        "Current Location".into()
    } else {
        city.to_string()
    }
}

/// Quick validation: the response should look like an IP address, not an HTML page.
fn looks_like_ip(s: &str) -> bool {
    !s.is_empty()
        && !s.contains('<')
        && s.chars()
            .all(|c| c.is_ascii_hexdigit() || c == '.' || c == ':')
}

// ── Nominatim reverse geocoding ─────────────────────────────────────────

async fn reverse_geocode(lat: f64, lon: f64) -> anyhow::Result<String> {
    let url = format!(
        "https://nominatim.openstreetmap.org/reverse?lat={lat:.6}&lon={lon:.6}&format=json&zoom=10"
    );
    let body = http::http_get(&url).await?;
    let json: serde_json::Value = serde_json::from_str(&body)?;
    let address = &json["address"];

    let city = address["city"]
        .as_str()
        .or_else(|| address["town"].as_str())
        .or_else(|| address["village"].as_str())
        .unwrap_or("");

    if !city.is_empty() {
        Ok(city.to_string())
    } else {
        Ok("Current Location".to_string())
    }
}

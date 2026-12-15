//! Client for the public Pebble app store API. Knows nothing about the UI.

use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use reqwest::Url;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use slint::{Rgba8Pixel, SharedPixelBuffer};

const API_URL: &str = "https://appstore-api.repebble.com/api/v1";
// Public, search-only credentials shipped in the open-source Pebble mobile app.
const SEARCH_URL: &str = "https://appsearch.cluster.repebble.com/1/indexes/apps/query";
const SEARCH_APP_ID: &str = "GM3S9TRYO4";
const SEARCH_API_KEY: &str = "0b83b4f8e4e8e9793d2f1f93c21894aa";

pub const PAGE_SIZE: usize = 24;
const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_SIDE: u32 = 1024;
/// Matches the daemon's own PBW limit.
const MAX_PBW_BYTES: usize = 32 * 1024 * 1024;
const MAX_CACHED_IMAGES: usize = 150;

pub type Pixels = SharedPixelBuffer<Rgba8Pixel>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Watchface,
    Watchapp,
}

impl Kind {
    /// Path segment used by the listing endpoints.
    fn path(self) -> &'static str {
        match self {
            Self::Watchface => "faces",
            Self::Watchapp => "apps",
        }
    }

    /// `type` field and search tag.
    fn tag(self) -> &'static str {
        match self {
            Self::Watchface => "watchface",
            Self::Watchapp => "watchapp",
        }
    }
}

/// A collection or category the store's home page offers for one [`Kind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    slug: String,
    category: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    Section(Section),
    Search(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedApp {
    pub id: String,
    pub uuid: String,
    pub title: String,
    pub author: String,
    pub hearts: i32,
    pub image_url: Option<String>,
}

#[derive(Debug)]
pub struct Page {
    pub apps: Vec<ListedApp>,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppDetail {
    pub listed: ListedApp,
    pub category: String,
    pub description: String,
    pub version: String,
    pub release_notes: String,
    pub permissions: Vec<String>,
    pub screenshots: Vec<String>,
    /// `None` when no release can be downloaded.
    pub pbw_url: Option<String>,
    pub supported: bool,
    /// Name of a phone app this watchapp cannot work without.
    pub required_companion: Option<String>,
}

/// Map a daemon-reported model to the store's `hardware` filter.
pub fn platform_codename(model: &str) -> Option<&'static str> {
    [
        "aplite", "basalt", "chalk", "diorite", "emery", "flint", "gabbro",
    ]
    .into_iter()
    .find(|codename| *codename == model)
}

// ── Wire format ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct WireHome {
    #[serde(default)]
    collections: Vec<WireSection>,
    #[serde(default)]
    categories: Vec<WireSection>,
}

#[derive(Deserialize)]
struct WireSection {
    name: String,
    slug: String,
}

#[derive(Deserialize)]
struct WirePage {
    data: Vec<Value>,
    #[serde(default)]
    links: WirePageLinks,
}

#[derive(Default, Deserialize)]
struct WirePageLinks {
    #[serde(rename = "nextPage")]
    next_page: Option<String>,
}

#[derive(Deserialize)]
struct WireSearch {
    hits: Vec<Value>,
    page: usize,
    #[serde(rename = "nbPages")]
    page_count: usize,
}

/// Listing entries give one URL per size; search hits give a bare URL.
#[derive(Deserialize)]
#[serde(untagged)]
enum WireImage {
    Url(String),
    Sizes(BTreeMap<String, String>),
}

impl WireImage {
    fn into_url(self) -> Option<String> {
        match self {
            Self::Url(url) => Some(url),
            Self::Sizes(sizes) => sizes.into_values().next(),
        }
        .filter(|url| !url.is_empty())
    }
}

#[derive(Deserialize)]
struct WireApp {
    id: String,
    uuid: Option<String>,
    title: String,
    author: Option<String>,
    hearts: Option<i32>,
    category: Option<String>,
    description: Option<String>,
    capabilities: Option<Vec<String>>,
    screenshot_images: Option<Vec<WireImage>>,
    /// Search hits only: screenshots per hardware platform.
    asset_collections: Option<Vec<WireAssets>>,
    latest_release: Option<WireRelease>,
    /// Mixes platform and phone entries, so each value is inspected loosely.
    compatibility: Option<HashMap<String, Value>>,
    /// An object in listings, but an opaque string in search hits.
    companions: Option<Value>,
}

#[derive(Deserialize)]
struct WireAssets {
    hardware_platform: String,
    #[serde(default)]
    screenshots: Vec<String>,
}

#[derive(Deserialize)]
struct WireRelease {
    pbw_file: Option<String>,
    release_notes: Option<String>,
    version: Option<String>,
}

impl WireApp {
    fn supports(&self, platform: Option<&str>) -> bool {
        let (Some(platform), Some(compatibility)) = (platform, &self.compatibility) else {
            return true;
        };
        compatibility
            .get(platform)
            .and_then(|entry| entry["supported"].as_bool())
            .unwrap_or(false)
    }

    fn take_screenshots(&mut self, platform: Option<&str>) -> Vec<String> {
        let for_platform = self
            .asset_collections
            .take()
            .into_iter()
            .flatten()
            .find(|assets| {
                Some(assets.hardware_platform.as_str()) == platform
                    && !assets.screenshots.is_empty()
            })
            .map(|assets| assets.screenshots);
        for_platform.unwrap_or_else(|| {
            self.screenshot_images
                .take()
                .into_iter()
                .flatten()
                .filter_map(WireImage::into_url)
                .collect()
        })
    }

    fn into_listed(mut self, platform: Option<&str>) -> ListedApp {
        let image_url = self.take_screenshots(platform).into_iter().next();
        self.listed(image_url)
    }

    fn listed(&self, image_url: Option<String>) -> ListedApp {
        ListedApp {
            id: self.id.clone(),
            uuid: self.uuid.as_deref().unwrap_or_default().to_lowercase(),
            title: self.title.trim().to_owned(),
            author: self.author.as_deref().unwrap_or_default().trim().to_owned(),
            hearts: self.hearts.unwrap_or(0),
            image_url,
        }
    }

    fn into_detail(mut self, platform: Option<&str>) -> AppDetail {
        let supported = self.supports(platform);
        let screenshots = self.take_screenshots(platform);
        let listed = self.listed(screenshots.first().cloned());
        let required_companion = self.companions.as_ref().and_then(|companions| {
            ["android", "ios"]
                .into_iter()
                .map(|phone| &companions[phone])
                .find(|companion| companion["required"].as_bool() == Some(true))
                .map(|companion| companion["name"].as_str().unwrap_or_default().to_owned())
        });
        let (pbw_url, release_notes, version) = match self.latest_release {
            Some(release) => (
                release.pbw_file.filter(|url| !url.is_empty()),
                release.release_notes,
                release.version,
            ),
            None => (None, None, None),
        };
        AppDetail {
            listed,
            category: self.category.unwrap_or_default(),
            description: plain_text(self.description),
            version: version.unwrap_or_default(),
            release_notes: plain_text(release_notes),
            permissions: self
                .capabilities
                .unwrap_or_default()
                .into_iter()
                .filter(|capability| capability != "configurable")
                .collect(),
            screenshots,
            pbw_url,
            supported,
            required_companion,
        }
    }
}

fn plain_text(text: Option<String>) -> String {
    text.unwrap_or_default().replace('\r', "").trim().to_owned()
}

/// Skip malformed entries so one bad app cannot hide a whole page.
fn decode_apps(entries: Vec<Value>) -> impl Iterator<Item = WireApp> {
    entries.into_iter().filter_map(|entry| {
        serde_json::from_value::<WireApp>(entry)
            .inspect_err(|error| tracing::debug!("skipping app store entry: {error}"))
            .ok()
    })
}

fn decode_sections(home: WireHome, kind: Kind) -> Vec<Section> {
    let collections = home
        .collections
        .into_iter()
        // Bulk machine-made faces; the official app hides these by default too.
        .filter(|section| section.slug != "all-generated")
        .map(|section| (section, false));
    let categories = home
        .categories
        .into_iter()
        // The only face category is "Faces", which duplicates the "all" collection.
        .filter(|_| kind == Kind::Watchapp)
        .map(|section| (section, true));
    collections
        .chain(categories)
        .map(|(section, category)| Section {
            name: section.name,
            slug: section.slug,
            category,
        })
        .collect()
}

fn decode_page(page: WirePage, platform: Option<&str>) -> Page {
    // The API can return fewer entries than requested mid-listing, but always
    // links a next page until it runs out.
    let has_more = page.links.next_page.is_some() && !page.data.is_empty();
    Page {
        apps: decode_apps(page.data)
            .filter(|app| app.supports(platform))
            .map(|app| app.into_listed(platform))
            .collect(),
        has_more,
    }
}

fn decode_search(search: WireSearch, platform: Option<&str>) -> Page {
    Page {
        has_more: search.page + 1 < search.page_count,
        apps: decode_apps(search.hits)
            .filter(|app| app.supports(platform))
            .map(|app| app.into_listed(platform))
            .collect(),
    }
}

fn section_url(
    section: &Section,
    kind: Kind,
    platform: Option<&str>,
    page: usize,
) -> anyhow::Result<Url> {
    let mut url = Url::parse(API_URL)?;
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|()| anyhow!("invalid API URL"))?;
        if section.category {
            path.extend(["apps", "category", &section.slug]);
        } else {
            path.extend(["apps", "collection", &section.slug, kind.path()]);
        }
    }
    add_hardware(&mut url, platform);
    url.query_pairs_mut()
        .append_pair("limit", &PAGE_SIZE.to_string())
        .append_pair("offset", &(page * PAGE_SIZE).to_string());
    Ok(url)
}

fn add_hardware(url: &mut Url, platform: Option<&str>) {
    if let Some(platform) = platform {
        url.query_pairs_mut()
            .append_pair("hardware", platform)
            .append_pair("filter_hardware", "true");
    }
}

/// Decode a store image, keeping the first frame of animated screenshots.
fn decode_image(bytes: &[u8]) -> anyhow::Result<Pixels> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode()?.into_rgba8();
    Ok(SharedPixelBuffer::clone_from_slice(
        image.as_raw(),
        image.width(),
        image.height(),
    ))
}

// ── HTTP ─────────────────────────────────────────────────────────────────────

pub struct AppStore {
    http: reqwest::Client,
    images: Mutex<HashMap<String, Pixels>>,
    image_slots: tokio::sync::Semaphore,
}

impl AppStore {
    pub fn new() -> anyhow::Result<Self> {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        Ok(Self {
            http: reqwest::Client::builder()
                .user_agent(concat!("cobble/", env!("CARGO_PKG_VERSION")))
                .https_only(true)
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(20))
                .build()?,
            images: Mutex::new(HashMap::new()),
            image_slots: tokio::sync::Semaphore::new(8),
        })
    }

    pub async fn sections(
        &self,
        kind: Kind,
        platform: Option<&str>,
    ) -> anyhow::Result<Vec<Section>> {
        let mut url = Url::parse(&format!("{API_URL}/home/{}", kind.path()))?;
        add_hardware(&mut url, platform);
        let sections = decode_sections(self.json(self.http.get(url)).await?, kind);
        if sections.is_empty() {
            bail!("the store returned no sections");
        }
        Ok(sections)
    }

    pub async fn page(
        &self,
        kind: Kind,
        query: &Query,
        platform: Option<&str>,
        page: usize,
    ) -> anyhow::Result<Page> {
        match query {
            Query::Section(section) => {
                let url = section_url(section, kind, platform, page)?;
                Ok(decode_page(self.json(self.http.get(url)).await?, platform))
            }
            Query::Search(text) => {
                let request = self
                    .http
                    .post(SEARCH_URL)
                    .header("X-Algolia-Application-Id", SEARCH_APP_ID)
                    .header("X-Algolia-API-Key", SEARCH_API_KEY)
                    .json(&json!({
                        "query": text,
                        "tagFilters": [kind.tag()],
                        "page": page,
                        "hitsPerPage": PAGE_SIZE,
                    }));
                Ok(decode_search(self.json(request).await?, platform))
            }
        }
    }

    pub async fn detail(&self, id: &str, platform: Option<&str>) -> anyhow::Result<AppDetail> {
        let mut url = Url::parse(API_URL)?;
        url.path_segments_mut()
            .map_err(|()| anyhow!("invalid API URL"))?
            .extend(["apps", "id", id]);
        if let Some(platform) = platform {
            // Selects matching screenshots. Incompatible apps must still load.
            url.query_pairs_mut().append_pair("hardware", platform);
        }
        let page: WirePage = self.json(self.http.get(url)).await?;
        decode_apps(page.data)
            .next()
            .map(|app| app.into_detail(platform))
            .context("the store has no details for this app")
    }

    pub async fn download_pbw(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        self.bytes(self.http.get(url), MAX_PBW_BYTES).await
    }

    pub async fn image(&self, url: &str) -> anyhow::Result<Pixels> {
        if let Some(pixels) = self.images.lock().unwrap().get(url) {
            return Ok(pixels.clone());
        }
        let _slot = self.image_slots.acquire().await?;
        let bytes = self.bytes(self.http.get(url), MAX_IMAGE_BYTES).await?;
        let pixels = tokio::task::spawn_blocking(move || decode_image(&bytes)).await??;
        let mut images = self.images.lock().unwrap();
        if images.len() >= MAX_CACHED_IMAGES {
            images.clear();
        }
        images.insert(url.to_owned(), pixels.clone());
        Ok(pixels)
    }

    async fn json<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> anyhow::Result<T> {
        let bytes = self.bytes(request, MAX_JSON_BYTES).await?;
        serde_json::from_slice(&bytes).context("decode app store response")
    }

    async fn bytes(
        &self,
        request: reqwest::RequestBuilder,
        limit: usize,
    ) -> anyhow::Result<Vec<u8>> {
        let mut response = request.send().await?.error_for_status()?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > limit {
                bail!("app store response exceeds the size limit");
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing_entry() -> Value {
        json!({
            "id": "abc", "uuid": "AAAAAAAA-0000-0000-0000-000000000001",
            "title": "Weather ", "author": "Someone", "hearts": 12,
            "category": "Daily", "description": "Line one\r\nLine two",
            "capabilities": ["configurable", "location"],
            "compatibility": {
                "emery": {"supported": true}, "chalk": {"supported": false},
                "ios": {"supported": true, "min_js_version": 1}
            },
            "companions": {"android": {"name": "Helper", "required": true}, "ios": null},
            "screenshot_images": [{"144x168": "https://example.com/1.png"}, {"144x168": ""}],
            "latest_release": {
                "pbw_file": "https://example.com/a.pbw", "release_notes": null, "version": "1.2"
            }
        })
    }

    #[test]
    fn listing_skips_malformed_and_incompatible_apps() {
        let page = |platform| {
            decode_page(
                serde_json::from_value(json!({
                    "data": [listing_entry(), {"title": "no id"}],
                    "links": {"nextPage": "https://example.com/next"}
                }))
                .unwrap(),
                platform,
            )
        };
        let emery = page(Some("emery"));
        assert!(emery.has_more);
        assert_eq!(emery.apps.len(), 1);
        assert_eq!(emery.apps[0].title, "Weather");
        assert_eq!(
            emery.apps[0].uuid, "aaaaaaaa-0000-0000-0000-000000000001",
            "UUIDs are normalised to match the daemon's"
        );
        assert_eq!(
            emery.apps[0].image_url.as_deref(),
            Some("https://example.com/1.png")
        );
        assert!(page(Some("chalk")).apps.is_empty());
        assert_eq!(page(None).apps.len(), 1, "unknown watches see everything");
    }

    #[test]
    fn an_empty_page_ends_the_listing() {
        let page = decode_page(
            serde_json::from_value(json!({"data": [], "links": {"nextPage": "x"}})).unwrap(),
            None,
        );
        assert!(!page.has_more);
    }

    #[test]
    fn detail_reports_release_companion_and_compatibility() {
        let decode = |platform| {
            decode_apps(vec![listing_entry()])
                .next()
                .unwrap()
                .into_detail(platform)
        };
        let detail = decode(Some("emery"));
        assert!(detail.supported);
        assert_eq!(detail.description, "Line one\nLine two");
        assert_eq!(detail.version, "1.2");
        assert_eq!(detail.release_notes, "");
        assert_eq!(detail.permissions, ["location"]);
        assert_eq!(detail.screenshots, ["https://example.com/1.png"]);
        assert_eq!(detail.pbw_url.as_deref(), Some("https://example.com/a.pbw"));
        assert_eq!(detail.required_companion.as_deref(), Some("Helper"));
        assert!(!decode(Some("chalk")).supported);
    }

    #[test]
    fn search_hits_prefer_screenshots_for_the_connected_watch() {
        let hit = json!({
            "id": "abc", "title": "Weather", "companions": "00",
            "screenshot_images": ["https://example.com/aplite.png"],
            "asset_collections": [
                {"hardware_platform": "aplite", "screenshots": ["https://example.com/aplite.png"]},
                {"hardware_platform": "emery", "screenshots": ["https://example.com/emery.png"]}
            ]
        });
        let image = |platform| {
            let search = serde_json::from_value(json!({"hits": [hit], "page": 1, "nbPages": 2}));
            let page = decode_search(search.unwrap(), platform);
            assert!(!page.has_more);
            page.apps[0].image_url.clone().unwrap()
        };
        assert_eq!(image(Some("emery")), "https://example.com/emery.png");
        assert_eq!(image(None), "https://example.com/aplite.png");
    }

    #[test]
    fn section_urls_page_and_filter_by_hardware() {
        let home = || {
            serde_json::from_value(json!({
                "collections": [
                    {"name": "All", "slug": "all"}, {"name": "Generated", "slug": "all-generated"}
                ],
                "categories": [{"name": "Tools", "slug": "a/b"}]
            }))
            .unwrap()
        };
        assert_eq!(decode_sections(home(), Kind::Watchface).len(), 1);
        let sections = decode_sections(home(), Kind::Watchapp);
        assert_eq!(
            section_url(&sections[0], Kind::Watchapp, Some("emery"), 2)
                .unwrap()
                .as_str(),
            "https://appstore-api.repebble.com/api/v1/apps/collection/all/apps\
             ?hardware=emery&filter_hardware=true&limit=24&offset=48"
        );
        assert_eq!(
            section_url(&sections[1], Kind::Watchapp, None, 0)
                .unwrap()
                .as_str(),
            "https://appstore-api.repebble.com/api/v1/apps/category/a%2Fb?limit=24&offset=0"
        );
    }

    #[test]
    fn images_decode_and_oversized_images_are_rejected() {
        let encode = |width, height| {
            let mut bytes = Cursor::new(Vec::new());
            image::RgbaImage::from_pixel(width, height, image::Rgba([1, 2, 3, 255]))
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            bytes.into_inner()
        };
        let pixels = decode_image(&encode(4, 3)).unwrap();
        assert_eq!((pixels.width(), pixels.height()), (4, 3));
        assert!(decode_image(&encode(MAX_IMAGE_SIDE + 1, 1)).is_err());
        assert!(decode_image(b"not an image").is_err());
    }

    /// `cargo test -p cobble live_store -- --ignored`
    #[tokio::test]
    #[ignore = "contacts the public app store"]
    async fn live_store_browse_search_and_download() {
        let store = AppStore::new().unwrap();
        let platform = Some("emery");
        for kind in [Kind::Watchface, Kind::Watchapp] {
            let sections = store.sections(kind, platform).await.unwrap();
            for section in &sections {
                let query = Query::Section(section.clone());
                let page = store.page(kind, &query, platform, 0).await.unwrap();
                println!("{kind:?} {}: {}", section.name, page.apps.len());
            }
            let query = Query::Search("weather".into());
            let page = store.page(kind, &query, platform, 0).await.unwrap();
            assert!(page.apps.len() > 5 && page.has_more);
            let detail = store.detail(&page.apps[0].id, platform).await.unwrap();
            store.image(&detail.screenshots[0]).await.unwrap();
            let pbw = store.download_pbw(&detail.pbw_url.unwrap()).await.unwrap();
            assert!(pbw.starts_with(b"PK"), "a PBW is a ZIP archive");
        }
    }
}

//! Connects the Apps tab to the app store and the install action.
//!
//! All state lives on the UI thread. Network work runs on the Tokio runtime and
//! results are applied only if the request that started them is still current.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel, Weak};
use tracing::{debug, warn};

use crate::appstore::{
    AppDetail, AppStore, Kind, ListedApp, Page, Pixels, Query, Section, platform_codename,
};
use crate::{AppWindow, StoreDetail, StoreItem, StoreState, finish_install, install_pbw_bytes};

const MAX_SCREENSHOTS: usize = 6;

struct Catalogue {
    opened: bool,
    platform: Option<&'static str>,
    kind: Kind,
    sections: HashMap<Kind, Vec<Section>>,
    section: usize,
    search: String,
    next_page: usize,
    /// Bumped whenever the listing restarts, so late responses are dropped.
    list_generation: u64,
    detail_generation: u64,
    pbw_url: Option<String>,
}

struct StoreView {
    window: Weak<AppWindow>,
    rt: tokio::runtime::Handle,
    store: Arc<AppStore>,
    items: Rc<VecModel<StoreItem>>,
    catalogue: RefCell<Catalogue>,
}

/// Register the Apps tab's callbacks. Nothing is fetched until the
/// store is browsed.
pub fn connect(window: &AppWindow, rt: &tokio::runtime::Handle) -> anyhow::Result<()> {
    let view = Rc::new(StoreView {
        window: window.as_weak(),
        rt: rt.clone(),
        store: Arc::new(AppStore::new()?),
        items: Rc::default(),
        catalogue: RefCell::new(Catalogue {
            opened: false,
            platform: None,
            kind: Kind::Watchface,
            sections: HashMap::new(),
            section: 0,
            search: String::new(),
            next_page: 0,
            list_generation: 0,
            detail_generation: 0,
            pbw_url: None,
        }),
    });
    let state = window.global::<StoreState>();
    state.set_items(ModelRc::from(view.items.clone()));

    let on = |handler: fn(&Rc<StoreView>)| {
        let view = view.clone();
        move || handler(&view)
    };
    state.on_watch_changed(on(|view| {
        if view.catalogue.borrow().opened {
            view.open();
        }
    }));
    state.on_load_more(on(|view| view.load_page()));
    state.on_retry(on(|view| view.load_page()));
    state.on_install(on(|view| view.install()));
    state.on_select_kind({
        let view = view.clone();
        move |index| {
            let kind = if index == 0 {
                Kind::Watchface
            } else {
                Kind::Watchapp
            };
            let restart = {
                let mut catalogue = view.catalogue.borrow_mut();
                let changed = catalogue.kind != kind;
                if changed {
                    catalogue.kind = kind;
                    catalogue.section = 0;
                }
                changed && catalogue.opened
            };
            if restart {
                view.restart();
            } else {
                view.open();
            }
        }
    });
    state.on_select_section({
        let view = view.clone();
        move |index| {
            view.catalogue.borrow_mut().section = index as usize;
            view.restart();
        }
    });
    state.on_search({
        let view = view.clone();
        move |text| {
            let text = text.trim().to_owned();
            if view.catalogue.borrow().search == text {
                return;
            }
            view.catalogue.borrow_mut().search = text;
            view.restart();
        }
    });
    state.on_open_detail(move |id| view.open_detail(&id));
    Ok(())
}

/// Refresh installed markers after the daemon's registry or the shown apps change.
pub fn sync_installed(window: &AppWindow) {
    let installed: HashMap<String, _> = window
        .get_installed_apps()
        .iter()
        .filter(|app| app.state == "installed")
        .map(|app| (app.uuid.to_lowercase(), app))
        .collect();
    let state = window.global::<StoreState>();
    let items = state.get_items();
    for (row, mut item) in items.iter().enumerate() {
        let is_installed = installed.contains_key(item.uuid.as_str());
        if item.installed != is_installed {
            item.installed = is_installed;
            items.set_row_data(row, item);
        }
    }
    let current = installed.get(state.get_detail().uuid.as_str());
    state.set_installed_version(current.map(|app| app.version.clone()).unwrap_or_default());
    state.set_installed_configurable(current.is_some_and(|app| app.configurable));
}

impl StoreView {
    /// Load the catalogue on first use, and again if a different watch connects.
    fn open(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let state = window.global::<StoreState>();
        {
            let mut catalogue = self.catalogue.borrow_mut();
            // Keep the last known watch while disconnected.
            let platform = platform_codename(&window.get_wi_model()).or(catalogue.platform);
            if catalogue.opened && catalogue.platform == platform {
                return;
            }
            catalogue.opened = true;
            catalogue.platform = platform;
            catalogue.sections.clear();
            catalogue.section = 0;
            state.set_platform(platform.unwrap_or_default().into());
        }
        self.restart();
        if state.get_detail_open() {
            self.open_detail(&state.get_detail().id);
        }
    }

    fn restart(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let state = window.global::<StoreState>();
        {
            let mut catalogue = self.catalogue.borrow_mut();
            catalogue.list_generation += 1;
            catalogue.next_page = 0;
            state.set_kind_index((catalogue.kind == Kind::Watchapp) as i32);
            state.set_section_index(catalogue.section as i32);
            state.set_active_search(catalogue.search.as_str().into());
            show_sections(&state, catalogue.sections.get(&catalogue.kind));
        }
        self.items.clear();
        state.set_has_more(false);
        state.set_loading(false);
        self.load_page();
    }

    fn load_page(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let state = window.global::<StoreState>();
        if state.get_loading() {
            return;
        }
        state.set_loading(true);
        state.set_error("".into());

        let catalogue = self.catalogue.borrow();
        let generation = catalogue.list_generation;
        let (kind, platform, page) = (catalogue.kind, catalogue.platform, catalogue.next_page);
        let (section, search) = (catalogue.section, catalogue.search.clone());
        let cached = catalogue.sections.get(&kind).cloned();
        drop(catalogue);

        let store = self.store.clone();
        let request = async move {
            if !search.is_empty() {
                let query = Query::Search(search);
                return Ok((cached, store.page(kind, &query, platform, page).await?));
            }
            let sections = match cached {
                Some(sections) => sections,
                None => store.sections(kind, platform).await?,
            };
            let query = Query::Section(
                sections
                    .get(section)
                    .or(sections.first())
                    .ok_or_else(|| anyhow::anyhow!("the store returned no sections"))?
                    .clone(),
            );
            let listing = store.page(kind, &query, platform, page).await?;
            Ok((Some(sections), listing))
        };
        self.run(request, move |view, window, result| {
            if view.catalogue.borrow().list_generation != generation {
                return;
            }
            let state = window.global::<StoreState>();
            state.set_loading(false);
            match result {
                Ok((sections, listing)) => {
                    if let Some(sections) = sections {
                        show_sections(&state, Some(&sections));
                        view.catalogue.borrow_mut().sections.insert(kind, sections);
                    }
                    view.catalogue.borrow_mut().next_page = page + 1;
                    state.set_has_more(listing.has_more);
                    view.append(listing, generation);
                    sync_installed(window);
                }
                Err(error) => state.set_error(error_message(&error).into()),
            }
        });
    }

    fn append(self: &Rc<Self>, page: Page, generation: u64) {
        // A listing that changes between requests can repeat entries.
        let mut known: HashSet<String> = self.items.iter().map(|item| item.id.into()).collect();
        for app in page.apps {
            if !known.insert(app.id.clone()) {
                continue;
            }
            let row = self.items.row_count();
            self.items.push(store_item(&app));
            let Some(url) = app.image_url else { continue };
            self.load_image(url, move |view, _, image| {
                if view.catalogue.borrow().list_generation == generation
                    && let Some(mut item) = view.items.row_data(row)
                {
                    item.image = image;
                    view.items.set_row_data(row, item);
                }
            });
        }
    }

    fn open_detail(self: &Rc<Self>, id: &str) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let state = window.global::<StoreState>();
        let (generation, platform) = {
            let mut catalogue = self.catalogue.borrow_mut();
            catalogue.detail_generation += 1;
            catalogue.pbw_url = None;
            (catalogue.detail_generation, catalogue.platform)
        };
        // Show what the card already knows while the rest loads.
        if state.get_detail().id != id {
            let item = self.items.iter().find(|item| item.id == id);
            let item = item.unwrap_or_default();
            state.set_screenshots(ModelRc::default());
            state.set_detail(StoreDetail {
                id: id.into(),
                uuid: item.uuid,
                title: item.title,
                author: item.author,
                ..Default::default()
            });
        }
        if !window.get_action_busy() {
            window.set_action_status("".into());
            window.set_action_error(false);
        }
        state.set_detail_loading(true);
        state.set_detail_error("".into());
        state.set_detail_open(true);
        sync_installed(&window);

        let store = self.store.clone();
        let id = id.to_owned();
        let request = async move { store.detail(&id, platform).await };
        self.run(request, move |view, window, result| {
            if view.catalogue.borrow().detail_generation != generation {
                return;
            }
            let state = window.global::<StoreState>();
            state.set_detail_loading(false);
            match result {
                Ok(mut detail) => {
                    view.catalogue.borrow_mut().pbw_url = detail.pbw_url.clone();
                    let screenshots = std::mem::take(&mut detail.screenshots);
                    state.set_detail(store_detail(detail));
                    view.show_screenshots(&state, screenshots, generation);
                    sync_installed(window);
                }
                Err(error) => state.set_detail_error(error_message(&error).into()),
            }
        });
    }

    fn show_screenshots(
        self: &Rc<Self>,
        state: &StoreState,
        mut urls: Vec<String>,
        generation: u64,
    ) {
        urls.truncate(MAX_SCREENSHOTS);
        let shots = Rc::new(VecModel::from(vec![Image::default(); urls.len()]));
        state.set_screenshots(ModelRc::from(shots.clone()));
        for (row, url) in urls.into_iter().enumerate() {
            let shots = shots.clone();
            self.load_image(url, move |view, _, image| {
                if view.catalogue.borrow().detail_generation == generation {
                    shots.set_row_data(row, image);
                }
            });
        }
    }

    /// Download the shown app's PBW and hand it to the daemon.
    fn install(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some(url) = self.catalogue.borrow().pbw_url.clone() else {
            return;
        };
        if window.get_action_busy() {
            return;
        }
        let name = window.global::<StoreState>().get_detail().title.to_string();
        window.set_action_busy(true);
        window.set_action_error(false);
        window.set_action_progress(-1);
        window.set_action_status(format!("Downloading {name}…").into());

        let store = self.store.clone();
        let weak = self.window.clone();
        self.rt.spawn(async move {
            let result = match store.download_pbw(&url).await {
                Ok(pbw) => install_pbw_bytes(&weak, &name, pbw).await,
                Err(error) => {
                    warn!("app store download of {url} failed: {error:#}");
                    Err(cobble_client::Error::Failure(format!(
                        "app store download: {error}"
                    )))
                }
            };
            finish_install(weak, result, format!("{name} installed."));
        });
    }

    fn load_image(
        self: &Rc<Self>,
        url: String,
        apply: impl FnOnce(&Rc<Self>, &AppWindow, Image) + 'static,
    ) {
        let store = self.store.clone();
        let request = async move {
            let image: anyhow::Result<Pixels> = store.image(&url).await;
            image.inspect_err(|error| debug!("app store image {url}: {error:#}"))
        };
        self.run(request, move |view, window, result| {
            if let Ok(pixels) = result {
                apply(view, window, Image::from_rgba8(pixels));
            }
        });
    }

    /// Run `request` on Tokio, then `apply` its result on the UI thread.
    fn run<T: Send + 'static>(
        self: &Rc<Self>,
        request: impl Future<Output = anyhow::Result<T>> + Send + 'static,
        apply: impl FnOnce(&Rc<Self>, &AppWindow, anyhow::Result<T>) + 'static,
    ) {
        let view = self.clone();
        let task = self.rt.spawn(request);
        slint::spawn_local(async move {
            let result = task.await.unwrap_or_else(|error| Err(error.into()));
            if let Some(window) = view.window.upgrade() {
                apply(&view, &window, result);
            }
        })
        .ok();
    }
}

fn show_sections(state: &StoreState, sections: Option<&Vec<Section>>) {
    let names: Vec<SharedString> = sections
        .into_iter()
        .flatten()
        .map(|section| section.name.as_str().into())
        .collect();
    // Replacing an unchanged model would reset the section bar's scroll position.
    if !state.get_sections().iter().eq(names.iter().cloned()) {
        state.set_sections(ModelRc::new(VecModel::from(names)));
    }
}

fn store_item(app: &ListedApp) -> StoreItem {
    StoreItem {
        id: app.id.as_str().into(),
        uuid: app.uuid.as_str().into(),
        title: app.title.as_str().into(),
        author: app.author.as_str().into(),
        hearts: app.hearts,
        image: Image::default(),
        installed: false,
    }
}

fn store_detail(detail: AppDetail) -> StoreDetail {
    StoreDetail {
        id: detail.listed.id.into(),
        uuid: detail.listed.uuid.into(),
        title: detail.listed.title.into(),
        author: detail.listed.author.into(),
        category: detail.category.into(),
        hearts: detail.listed.hearts,
        version: detail.version.into(),
        description: detail.description.into(),
        release_notes: detail.release_notes.into(),
        permissions: detail.permissions.join(", ").into(),
        companion: detail.required_companion.unwrap_or_default().into(),
        supported: detail.supported,
        downloadable: detail.pbw_url.is_some(),
    }
}

fn error_message(error: &anyhow::Error) -> &'static str {
    warn!("app store request failed: {error:#}");
    match error.downcast_ref::<reqwest::Error>() {
        Some(error) if error.status().is_none() => {
            "The app store could not be reached. Check your internet connection."
        }
        _ => "The app store returned an unexpected response.",
    }
}

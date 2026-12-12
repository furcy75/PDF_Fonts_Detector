//! Interface graphique native multilingue (eframe / egui) pour PDF Fonts Detector v1.3.0.
//!
//! Fonctionnalités :
//! - Registre global multi-PDF (`GlobalFontRegistry`) avec dédoublonnage & ajout incrémental
//! - Coffre persistant de subsets (`SubsetVault`) conservé entre les sessions
//! - Extraction complète, fusion TrueType multi-PDF (Fontations) et extraction partielle (`_subset`)
//! - Bouton de recherche Web systématique à côté des extractions partielles/fusionnées

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Stroke, Vec2};

use crate::font_catalog::{build_web_search_url, FontCatalog};
use crate::font_downloader::download_font;
use crate::font_installer::install_font_files;
use crate::i18n::{AppSettings, Language, Strings};
use crate::models::{
    AggregatedFont, ExtractionMode, FontActionResult, GlobalFontRegistry, InstallStatus,
    SourceKind,
};
use crate::pdf_analyzer::{extract_embedded_font, ingest_pdfs_into_registry};
use crate::subset_vault::SubsetVault;
use crate::system_fonts::SystemFontIndex;

// Palette sombre ardoise moderne
const BG_APP: Color32 = Color32::from_rgb(15, 23, 42);
const BG_CARD: Color32 = Color32::from_rgb(30, 41, 59);
const BG_DROP_HOVER: Color32 = Color32::from_rgb(23, 37, 84);
const BG_LOG: Color32 = Color32::from_rgb(11, 18, 32);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(51, 65, 85);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(241, 245, 249);
const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);
const ACCENT_BLUE: Color32 = Color32::from_rgb(56, 189, 248);
const ACCENT_BLUE_BTN: Color32 = Color32::from_rgb(2, 132, 199);
const ACCENT_GREEN: Color32 = Color32::from_rgb(52, 211, 153);
const ACCENT_GREEN_BTN: Color32 = Color32::from_rgb(5, 150, 105);
const ACCENT_AMBER: Color32 = Color32::from_rgb(251, 191, 36);
const ACCENT_AMBER_BTN: Color32 = Color32::from_rgb(180, 83, 9);
const ACCENT_VIOLET: Color32 = Color32::from_rgb(167, 139, 250);
const ACCENT_VIOLET_BTN: Color32 = Color32::from_rgb(109, 40, 217);
const ACCENT_ROSE: Color32 = Color32::from_rgb(251, 113, 133);
const ACCENT_SPONSOR_BG: Color32 = Color32::from_rgb(190, 24, 93);
const SPONSOR_URL: &str = "https://github.com/sponsors/furcy75";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilterMode {
    All,
    Missing,
    Downloadable,
    Extractable,
    PartialSubsets,
    NotFound,
    Installed,
}

impl FilterMode {
    fn label(self, s: &'static Strings) -> &'static str {
        match self {
            FilterMode::All => s.filter_all,
            FilterMode::Missing => s.filter_missing,
            FilterMode::Downloadable => s.filter_downloadable,
            FilterMode::Extractable => s.filter_extractable,
            FilterMode::PartialSubsets => s.filter_partial,
            FilterMode::NotFound => s.filter_not_found,
            FilterMode::Installed => s.filter_installed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchAction {
    DownloadOrExtract,
    ExtractWithMode(ExtractionMode),
    Install,
}

enum WorkerEvent {
    Progress { fraction: f32, message: String },
    Log(String),
    SystemScanDone(SystemFontIndex),
    AnalysisDone {
        registry: GlobalFontRegistry,
        system_index: SystemFontIndex,
        catalog: FontCatalog,
        vault: SubsetVault,
    },
    BatchDone {
        results: Vec<FontActionResult>,
        updated_files: Vec<(usize, Vec<PathBuf>)>,
        new_system_index: Option<SystemFontIndex>,
    },
}

pub struct PdfFontsApp {
    lang: Language,
    system_index: Option<SystemFontIndex>,
    catalog: FontCatalog,
    vault: SubsetVault,
    registry: GlobalFontRegistry,
    download_dir: PathBuf,

    search_query: String,
    filter_mode: FilterMode,

    busy: bool,
    progress: f32,
    status_text: String,
    show_log: bool,
    logs: Vec<String>,
    banner_message: Option<(bool, String)>,

    rx: Receiver<WorkerEvent>,
    tx: Sender<WorkerEvent>,
    pending_initial_pdfs: Option<Vec<PathBuf>>,
    screenshot_out: Option<PathBuf>,
    screenshot_wait_frames: u8,
    screenshot_requested: bool,
}

impl PdfFontsApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        initial_pdfs: Vec<PathBuf>,
        override_lang: Option<Language>,
        screenshot_out: Option<PathBuf>,
    ) -> Self {
        apply_custom_theme(&cc.egui_ctx);

        let settings = AppSettings::load();
        let lang = override_lang
            .or_else(|| {
                settings
                    .language
                    .as_deref()
                    .and_then(Language::from_locale_tag)
            })
            .unwrap_or_else(Language::detect_system);

        let download_dir = settings.download_dir.unwrap_or_else(|| {
            dirs::download_dir()
                .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
                .join("PDF_Fonts_Detector")
        });

        let vault = SubsetVault::load();
        let (tx, rx) = mpsc::channel();
        let s = lang.strings();

        let mut app = Self {
            lang,
            system_index: None,
            catalog: FontCatalog::default(),
            vault,
            registry: GlobalFontRegistry::default(),
            download_dir,
            search_query: String::new(),
            filter_mode: FilterMode::All,
            busy: false,
            progress: 0.0,
            status_text: s.status_ready.to_string(),
            show_log: false,
            logs: Vec::new(),
            banner_message: None,
            rx,
            tx,
            pending_initial_pdfs: if initial_pdfs.is_empty() {
                None
            } else {
                Some(initial_pdfs)
            },
            screenshot_out,
            screenshot_wait_frames: 0,
            screenshot_requested: false,
        };

        if app.pending_initial_pdfs.is_none() {
            app.start_system_scan(&cc.egui_ctx);
        }
        app
    }

    fn has_loaded_pdfs(&self) -> bool {
        !self.registry.pdf_paths.is_empty()
    }

    fn save_settings(&self) {
        let settings = AppSettings {
            language: Some(self.lang.code().to_string()),
            download_dir: Some(self.download_dir.clone()),
        };
        settings.save();
    }

    fn log(&mut self, msg: impl Into<String>) {
        self.logs.push(msg.into());
        if self.logs.len() > 300 {
            let drain = self.logs.len() - 300;
            self.logs.drain(..drain);
        }
    }

    fn start_system_scan(&mut self, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let s = self.lang.strings();
        self.busy = true;
        self.progress = 0.25;
        self.status_text = s.status_scanning_pc.to_string();

        let tx = self.tx.clone();
        let ctx_clone = ctx.clone();
        thread::spawn(move || {
            let idx = SystemFontIndex::scan_system();
            let _ = tx.send(WorkerEvent::SystemScanDone(idx));
            ctx_clone.request_repaint();
        });
    }

    /// Ajoute un ou plusieurs PDF au `GlobalFontRegistry` (ou repart de zéro si `append == false`).
    fn start_pdf_ingestion(&mut self, paths: Vec<PathBuf>, append: bool, ctx: &egui::Context) {
        if self.busy || paths.is_empty() {
            return;
        }
        let s = self.lang.strings();
        self.busy = true;
        self.progress = 0.05;
        self.banner_message = None;
        self.status_text = s
            .status_analyzing_pdfs
            .replace("{n}", &paths.len().to_string());
        self.log(self.status_text.clone());

        let existing_index = self.system_index.clone();
        let mut catalog = self.catalog.clone();
        let mut vault = self.vault.clone();
        let mut registry = if append {
            self.registry.clone()
        } else {
            GlobalFontRegistry::default()
        };
        registry.errors.clear();

        let tx = self.tx.clone();
        let ctx_clone = ctx.clone();

        thread::spawn(move || {
            let sys_index = match existing_index {
                Some(idx) => idx,
                None => {
                    let _ = tx.send(WorkerEvent::Progress {
                        fraction: 0.1,
                        message: s.status_scanning_pc.to_string(),
                    });
                    ctx_clone.request_repaint();
                    let idx = SystemFontIndex::scan_system();
                    let _ = tx.send(WorkerEvent::Log(
                        s.status_ready_count
                            .replace("{n}", &idx.fonts.len().to_string()),
                    ));
                    idx
                }
            };

            ingest_pdfs_into_registry(&mut registry, &paths, &mut vault, |cur, total, msg| {
                let frac = 0.15 + (cur as f32 / total.max(1) as f32) * 0.40;
                let _ = tx.send(WorkerEvent::Progress {
                    fraction: frac,
                    message: msg.to_string(),
                });
                ctx_clone.request_repaint();
            });

            for err in &registry.errors {
                let _ = tx.send(WorkerEvent::Log(format!("[WARN] {err}")));
            }

            let _ = tx.send(WorkerEvent::Progress {
                fraction: 0.60,
                message: s.status_comparing_pc.to_string(),
            });
            ctx_clone.request_repaint();

            let mut missing_indices = Vec::new();
            for (i, font) in registry.fonts.iter_mut().enumerate() {
                let (st, matched) = sys_index.match_pdf_font(font);
                font.install_status = st;
                font.matched_system_font = matched;
                if st != InstallStatus::InstalledExact && font.catalog_match.is_none() {
                    missing_indices.push(i);
                }
            }

            if !missing_indices.is_empty() {
                let _ = tx.send(WorkerEvent::Progress {
                    fraction: 0.68,
                    message: s.status_loading_catalogs.to_string(),
                });
                ctx_clone.request_repaint();

                catalog.load_if_needed();
                if !catalog.last_network_warning.is_empty() {
                    let _ = tx.send(WorkerEvent::Log(format!(
                        "[NET] {}",
                        catalog.last_network_warning
                    )));
                }

                let total_missing = missing_indices.len().max(1);
                for (step, &font_idx) in missing_indices.iter().enumerate() {
                    let frac = 0.72 + ((step + 1) as f32 / total_missing as f32) * 0.26;
                    let family_name = registry.fonts[font_idx].family.clone();
                    let _ = tx.send(WorkerEvent::Progress {
                        fraction: frac,
                        message: s.status_searching_online.replace("{name}", &family_name),
                    });
                    ctx_clone.request_repaint();

                    let matched_cat = catalog.lookup(&registry.fonts[font_idx]);
                    registry.fonts[font_idx].catalog_match = matched_cat;
                }
            }

            for font in &mut registry.fonts {
                font.selected = font.is_recoverable();
            }

            let _ = tx.send(WorkerEvent::AnalysisDone {
                registry,
                system_index: sys_index,
                catalog,
                vault,
            });
            ctx_clone.request_repaint();
        });
    }

    fn start_batch_action(
        &mut self,
        action: BatchAction,
        target_indices: Vec<usize>,
        ctx: &egui::Context,
    ) {
        if self.busy || target_indices.is_empty() {
            return;
        }

        let items: Vec<(usize, AggregatedFont)> = target_indices
            .into_iter()
            .filter_map(|idx| self.registry.fonts.get(idx).cloned().map(|f| (idx, f)))
            .collect();
        if items.is_empty() {
            return;
        }

        let s = self.lang.strings();
        self.busy = true;
        self.progress = 0.05;
        self.banner_message = None;
        self.status_text = match action {
            BatchAction::DownloadOrExtract => s.status_downloading.to_string(),
            BatchAction::ExtractWithMode(_) => s.status_extracting.to_string(),
            BatchAction::Install => s.status_installing.to_string(),
        };

        let output_dir = self.download_dir.clone();
        let tx = self.tx.clone();
        let ctx_clone = ctx.clone();

        thread::spawn(move || {
            let _ = std::fs::create_dir_all(&output_dir);
            let total = items.len().max(1);
            let mut results = Vec::new();
            let mut updated_files: Vec<(usize, Vec<PathBuf>)> = Vec::new();
            let mut family_cache: HashMap<String, Vec<PathBuf>> = HashMap::new();
            let mut any_installed = false;

            for (step, (idx, font)) in items.into_iter().enumerate() {
                let frac = (step as f32 + 0.5) / total as f32;
                let display = font.display_name();
                let _ = tx.send(WorkerEvent::Progress {
                    fraction: frac,
                    message: s.status_processing.replace("{name}", &display),
                });
                ctx_clone.request_repaint();

                let acquire = |f: &AggregatedFont,
                               cache: &mut HashMap<String, Vec<PathBuf>>,
                               allow_extract: bool|
                 -> FontActionResult {
                    if f.can_download_online() {
                        if let Some(m) = f.catalog_match.as_ref() {
                            let key = format!("{:?}:{}", m.source, m.download_id.to_lowercase());
                            if let Some(cached) = cache.get(&key) {
                                return FontActionResult {
                                    font_name: f.display_name(),
                                    success: true,
                                    message: format!("Cached in batch ({} file(s)).", cached.len()),
                                    files: cached.clone(),
                                };
                            }
                            let res = download_font(f, &output_dir);
                            if res.success {
                                cache.insert(key, res.files.clone());
                            }
                            return res;
                        }
                    }
                    if allow_extract && f.can_extract_from_pdf() {
                        return extract_embedded_font(f, None, &output_dir);
                    }
                    FontActionResult {
                        font_name: f.display_name(),
                        success: false,
                        message: "Not available online and no extractable stream in loaded PDFs."
                            .to_string(),
                        files: Vec::new(),
                    }
                };

                match action {
                    BatchAction::DownloadOrExtract => {
                        let res = acquire(&font, &mut family_cache, true);
                        if res.success {
                            updated_files.push((idx, res.files.clone()));
                        }
                        let tag = if res.success { "OK" } else { "ERR" };
                        let _ = tx.send(WorkerEvent::Log(format!(
                            "[{tag}] {} : {}",
                            res.font_name, res.message
                        )));
                        results.push(res);
                    }
                    BatchAction::ExtractWithMode(mode) => {
                        let res = extract_embedded_font(&font, Some(mode), &output_dir);
                        if res.success {
                            updated_files.push((idx, res.files.clone()));
                        }
                        let tag = if res.success { "OK" } else { "ERR" };
                        let _ = tx.send(WorkerEvent::Log(format!(
                            "[{tag}] {} : {}",
                            res.font_name, res.message
                        )));
                        results.push(res);
                    }
                    BatchAction::Install => {
                        let mut existing_files: Vec<PathBuf> = font
                            .downloaded_files
                            .iter()
                            .filter(|p| p.is_file())
                            .cloned()
                            .collect();

                        if existing_files.is_empty() {
                            let acq = acquire(&font, &mut family_cache, true);
                            if !acq.success {
                                let _ = tx.send(WorkerEvent::Log(format!(
                                    "[ERR] {} : {}",
                                    acq.font_name, acq.message
                                )));
                                results.push(acq);
                                continue;
                            }
                            updated_files.push((idx, acq.files.clone()));
                            existing_files = acq.files;
                        }

                        let inst = install_font_files(&display, &existing_files, None);
                        if inst.success {
                            any_installed = true;
                        }
                        let tag = if inst.success { "OK" } else { "ERR" };
                        let _ = tx.send(WorkerEvent::Log(format!(
                            "[{tag}] {} : {}",
                            inst.font_name, inst.message
                        )));
                        results.push(inst);
                    }
                }
            }

            let new_system_index = if any_installed {
                let _ = tx.send(WorkerEvent::Progress {
                    fraction: 0.95,
                    message: s.status_refreshing_pc.to_string(),
                });
                ctx_clone.request_repaint();
                Some(SystemFontIndex::scan_system())
            } else {
                None
            };

            let _ = tx.send(WorkerEvent::BatchDone {
                results,
                updated_files,
                new_system_index,
            });
            ctx_clone.request_repaint();
        });
    }

    fn process_worker_events(&mut self) {
        let s = self.lang.strings();
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                WorkerEvent::Progress { fraction, message } => {
                    self.progress = fraction.clamp(0.0, 1.0);
                    self.status_text = message;
                }
                WorkerEvent::Log(msg) => {
                    self.log(msg);
                }
                WorkerEvent::SystemScanDone(idx) => {
                    let count = idx.fonts.len();
                    self.system_index = Some(idx);
                    self.busy = false;
                    self.progress = 1.0;
                    self.status_text = s.status_ready_count.replace("{n}", &count.to_string());
                    self.log(self.status_text.clone());

                    if let Some(sys) = self.system_index.as_ref() {
                        for font in &mut self.registry.fonts {
                            let (st, matched) = sys.match_pdf_font(font);
                            font.install_status = st;
                            font.matched_system_font = matched;
                        }
                    }
                }
                WorkerEvent::AnalysisDone {
                    registry,
                    system_index,
                    catalog,
                    vault,
                } => {
                    let font_count = registry.fonts.len();
                    let page_count = registry.total_pages;
                    let warn_text = if !registry.errors.is_empty() {
                        Some((false, registry.errors.join(" • ")))
                    } else {
                        None
                    };
                    self.system_index = Some(system_index);
                    self.catalog = catalog;
                    self.vault = vault;
                    self.registry = registry;
                    self.busy = false;
                    self.progress = 1.0;
                    self.status_text = s
                        .status_analysis_done
                        .replace("{fonts}", &font_count.to_string())
                        .replace("{pages}", &page_count.to_string());
                    self.banner_message = warn_text;
                    self.log(self.status_text.clone());
                }
                WorkerEvent::BatchDone {
                    results,
                    updated_files,
                    new_system_index,
                } => {
                    for (idx, files) in updated_files {
                        if let Some(font) = self.registry.fonts.get_mut(idx) {
                            for f in files {
                                if !font.downloaded_files.contains(&f) {
                                    font.downloaded_files.push(f);
                                }
                            }
                        }
                    }

                    if let Some(new_idx) = new_system_index {
                        self.system_index = Some(new_idx);
                        if let Some(sys) = self.system_index.as_ref() {
                            for font in &mut self.registry.fonts {
                                let (st, matched) = sys.match_pdf_font(font);
                                font.install_status = st;
                                font.matched_system_font = matched;
                                if st == InstallStatus::InstalledExact {
                                    font.selected = false;
                                }
                            }
                        }
                    }

                    let ok_cnt = results.iter().filter(|r| r.success).count();
                    let err_cnt = results.len() - ok_cnt;
                    // Afficher directement le détail si une seule police a été traitée (ex. avertissement subset)
                    let summary = if results.len() == 1 {
                        format!("{}: {}", results[0].font_name, results[0].message)
                    } else if err_cnt == 0 {
                        s.msg_batch_success.replace("{ok}", &ok_cnt.to_string())
                    } else {
                        s.msg_batch_partial
                            .replace("{ok}", &ok_cnt.to_string())
                            .replace("{err}", &err_cnt.to_string())
                    };
                    self.busy = false;
                    self.progress = 1.0;
                    self.status_text = summary.clone();
                    self.banner_message = Some((err_cnt == 0, summary));
                }
            }
        }
    }

    fn matches_filter(&self, font: &AggregatedFont) -> bool {
        let q = self.search_query.trim().to_lowercase();
        if !q.is_empty() {
            let haystack = format!(
                "{} {} {} {}",
                font.display_name(),
                font.raw_name,
                font.family,
                font.style
            )
            .to_lowercase();
            if !haystack.contains(&q) {
                return false;
            }
        }

        match self.filter_mode {
            FilterMode::All => true,
            FilterMode::Missing => font.install_status != InstallStatus::InstalledExact,
            FilterMode::Downloadable => {
                font.install_status != InstallStatus::InstalledExact && font.can_download_online()
            }
            FilterMode::Extractable => {
                font.install_status != InstallStatus::InstalledExact
                    && !font.can_download_online()
                    && font.can_extract_from_pdf()
            }
            FilterMode::PartialSubsets => {
                font.install_status != InstallStatus::InstalledExact
                    && !font.can_download_online()
                    && matches!(
                        font.extraction_mode(),
                        Some(ExtractionMode::Partial | ExtractionMode::MergedSubset)
                    )
            }
            FilterMode::NotFound => {
                font.install_status != InstallStatus::InstalledExact
                    && !font.can_download_online()
                    && !font.can_extract_from_pdf()
            }
            FilterMode::Installed => font.install_status == InstallStatus::InstalledExact,
        }
    }

    fn open_pdf_picker(&mut self, append: bool, ctx: &egui::Context) {
        if self.busy {
            return;
        }
        let s = self.lang.strings();
        if let Some(files) = rfd::FileDialog::new()
            .set_title(s.dialog_pick_pdf)
            .add_filter(s.dialog_pdf_filter, &["pdf"])
            .pick_files()
        {
            if !files.is_empty() {
                self.start_pdf_ingestion(files, append, ctx);
            }
        }
    }

    fn selected_recoverable_indices(&self, for_install: bool) -> Vec<usize> {
        self.registry
            .fonts
            .iter()
            .enumerate()
            .filter(|(_, f)| {
                f.selected
                    && (!for_install || f.install_status != InstallStatus::InstalledExact)
                    && (!f.downloaded_files.is_empty()
                        || f.can_download_online()
                        || f.can_extract_from_pdf())
            })
            .map(|(i, _)| i)
            .collect()
    }
}

impl eframe::App for PdfFontsApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.process_worker_events();

        if let Some(initial) = self.pending_initial_pdfs.take() {
            self.start_pdf_ingestion(initial, false, ctx);
        }

        // Mode capture d'écran CLI (--screenshot=chemin.png)
        if let Some(out_path) = self.screenshot_out.clone() {
            let captured = ctx.input(|i| {
                i.raw.events.iter().find_map(|ev| {
                    if let egui::Event::Screenshot { image, .. } = ev {
                        Some(image.clone())
                    } else {
                        None
                    }
                })
            });
            if let Some(img) = captured {
                let _ = save_color_image_png(&img, &out_path);
                self.screenshot_out = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if !self.busy && !self.screenshot_requested {
                self.screenshot_wait_frames = self.screenshot_wait_frames.saturating_add(1);
                ctx.request_repaint();
                if self.screenshot_wait_frames >= 4 {
                    self.screenshot_requested = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                        egui::UserData::default(),
                    ));
                }
            }
        }

        let s = self.lang.strings();

        // Glisser-déposer natif : ajoute incrémentalement au registre multi-PDF !
        let dropped_pdfs: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
                })
                .collect()
        });
        if !dropped_pdfs.is_empty() {
            self.start_pdf_ingestion(dropped_pdfs, true, ctx);
        }
        let is_hovering_files = ctx.input(|i| !i.raw.hovered_files.is_empty());

        // Barre inférieure (statut, coffre subsets, progression, journal, Sponsor)
        egui::TopBottomPanel::bottom("bottom_status")
            .frame(
                Frame::new()
                    .fill(BG_APP)
                    .inner_margin(Margin::symmetric(16, 10))
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&self.status_text)
                            .color(TEXT_PRIMARY)
                            .size(12.5),
                    );

                    let vault_count = self.vault.total_stored_subsets();
                    if vault_count > 0 {
                        ui.separator();
                        ui.label(
                            RichText::new(format!("{}: {vault_count}", s.vault_label))
                                .color(ACCENT_VIOLET)
                                .size(12.0),
                        )
                        .on_hover_text(format!(
                            "{}\n{}",
                            s.tip_vault_sources,
                            self.vault.root_dir().display()
                        ));
                        if ui
                            .add_enabled(!self.busy, egui::Button::new(s.btn_clear_vault).small())
                            .clicked()
                        {
                            let _ = self.vault.clear_all();
                            self.log("Subset vault cleared.");
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let sponsor_btn = egui::Button::new(
                            RichText::new(s.btn_sponsor)
                                .strong()
                                .color(Color32::WHITE)
                                .size(12.0),
                        )
                        .fill(ACCENT_SPONSOR_BG)
                        .corner_radius(CornerRadius::same(6));
                        if ui.add(sponsor_btn).on_hover_text(s.tip_sponsor).clicked() {
                            let _ = open::that(SPONSOR_URL);
                        }

                        let log_btn_text = if self.show_log {
                            s.btn_hide_log
                        } else {
                            s.btn_log
                        };
                        if ui.button(log_btn_text).clicked() {
                            self.show_log = !self.show_log;
                        }
                        if self.busy {
                            ui.add(
                                egui::ProgressBar::new(self.progress)
                                    .desired_width(190.0)
                                    .animate(true),
                            );
                        }
                    });
                });

                if self.show_log {
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(BG_LOG)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .max_height(110.0)
                                .stick_to_bottom(true)
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    if self.logs.is_empty() {
                                        ui.label(
                                            RichText::new(s.log_empty)
                                                .color(TEXT_MUTED)
                                                .monospace()
                                                .size(11.5),
                                        );
                                    } else {
                                        for line in &self.logs {
                                            ui.label(
                                                RichText::new(line)
                                                    .color(Color32::from_rgb(203, 213, 225))
                                                    .monospace()
                                                    .size(11.5),
                                            );
                                        }
                                    }
                                });
                        });
                }
            });

        // Panneau central principal
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG_APP).inner_margin(Margin::same(16)))
            .show(ctx, |ui| {
                // 1. En-tête + sélecteur de langue (15 langues) + ajout multi-PDF
                let mut language_changed = false;
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("PDF Fonts Detector")
                                .size(21.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            RichText::new(s.app_subtitle)
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let open_label = if self.has_loaded_pdfs() {
                            s.btn_add_pdf
                        } else {
                            s.btn_open_pdf
                        };
                        let open_btn = egui::Button::new(
                            RichText::new(open_label).strong().color(Color32::WHITE),
                        )
                        .fill(ACCENT_BLUE_BTN)
                        .corner_radius(CornerRadius::same(7))
                        .min_size(Vec2::new(118.0, 32.0));
                        if ui.add_enabled(!self.busy, open_btn).clicked() {
                            self.open_pdf_picker(self.has_loaded_pdfs(), ctx);
                        }

                        if self.has_loaded_pdfs() {
                            let clear_btn = egui::Button::new(s.btn_clear_session)
                                .corner_radius(CornerRadius::same(7))
                                .min_size(Vec2::new(0.0, 32.0));
                            if ui.add_enabled(!self.busy, clear_btn).clicked() {
                                self.registry = GlobalFontRegistry::default();
                                self.banner_message = None;
                                self.status_text = s.status_ready.to_string();
                            }
                        }

                        let refresh_btn = egui::Button::new(s.btn_refresh_pc)
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(0.0, 32.0));
                        if ui.add_enabled(!self.busy, refresh_btn).clicked() {
                            self.start_system_scan(ctx);
                        }

                        let prev_lang = self.lang;
                        egui::ComboBox::from_id_salt("language_selector")
                            .selected_text(self.lang.native_name())
                            .width(138.0)
                            .show_ui(ui, |ui| {
                                for &candidate in Language::ALL {
                                    ui.selectable_value(
                                        &mut self.lang,
                                        candidate,
                                        candidate.native_name(),
                                    );
                                }
                            });
                        if self.lang != prev_lang {
                            language_changed = true;
                        }
                    });
                });

                if language_changed {
                    self.save_settings();
                    if !self.busy {
                        let new_s = self.lang.strings();
                        if self.has_loaded_pdfs() {
                            self.status_text = new_s
                                .status_analysis_done
                                .replace("{fonts}", &self.registry.fonts.len().to_string())
                                .replace("{pages}", &self.registry.total_pages.to_string());
                        } else if let Some(sys) = &self.system_index {
                            self.status_text = new_s
                                .status_ready_count
                                .replace("{n}", &sys.fonts.len().to_string());
                        } else {
                            self.status_text = new_s.status_ready.to_string();
                        }
                    }
                }
                let s = self.lang.strings();

                ui.add_space(10.0);

                // 2. Zone de glisser-déposer multi-PDF
                let drop_fill = if is_hovering_files {
                    BG_DROP_HOVER
                } else {
                    BG_CARD
                };
                let drop_stroke = if is_hovering_files {
                    Stroke::new(2.0, ACCENT_BLUE)
                } else {
                    Stroke::new(1.5, BORDER_SUBTLE)
                };
                let drop_resp = Frame::new()
                    .fill(drop_fill)
                    .stroke(drop_stroke)
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(18, 12))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.vertical_centered(|ui| {
                            let drop_title = if self.has_loaded_pdfs() {
                                let preview: Vec<String> = self
                                    .registry
                                    .pdf_paths
                                    .iter()
                                    .take(3)
                                    .filter_map(|p| {
                                        p.file_name().and_then(|n| n.to_str()).map(str::to_string)
                                    })
                                    .collect();
                                let extra = if self.registry.pdf_paths.len() > 3 {
                                    format!(
                                        " (+{} {})",
                                        self.registry.pdf_paths.len() - 3,
                                        s.drop_more_suffix
                                    )
                                } else {
                                    String::new()
                                };
                                format!(
                                    "{} {}{}",
                                    s.drop_loaded_prefix,
                                    preview.join(", "),
                                    extra
                                )
                            } else {
                                s.drop_title_empty.to_string()
                            };
                            ui.label(
                                RichText::new(drop_title)
                                    .size(14.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.add_space(2.0);
                            let hint = if self.has_loaded_pdfs() {
                                format!(
                                    "{} PDF • {} {} • {}",
                                    self.registry.pdf_paths.len(),
                                    self.registry.total_pages,
                                    s.col_pages.to_lowercase(),
                                    s.drop_hint_loaded
                                )
                            } else {
                                s.drop_hint_empty.to_string()
                            };
                            ui.label(RichText::new(hint).size(11.5).color(TEXT_MUTED));
                        });
                    })
                    .response
                    .interact(egui::Sense::click());
                if drop_resp.clicked() && !self.busy {
                    self.open_pdf_picker(self.has_loaded_pdfs(), ctx);
                }

                ui.add_space(10.0);

                // 3. Cartes de statistiques agrégées
                let total = self.registry.fonts.len();
                let installed = self
                    .registry
                    .fonts
                    .iter()
                    .filter(|f| f.install_status == InstallStatus::InstalledExact)
                    .count();
                let downloadable = self
                    .registry
                    .fonts
                    .iter()
                    .filter(|f| {
                        f.install_status != InstallStatus::InstalledExact
                            && f.can_download_online()
                    })
                    .count();
                let extractable = self
                    .registry
                    .fonts
                    .iter()
                    .filter(|f| {
                        f.install_status != InstallStatus::InstalledExact
                            && !f.can_download_online()
                            && f.can_extract_from_pdf()
                    })
                    .count();
                let not_found = self
                    .registry
                    .fonts
                    .iter()
                    .filter(|f| {
                        f.install_status != InstallStatus::InstalledExact
                            && !f.can_download_online()
                            && !f.can_extract_from_pdf()
                    })
                    .count();

                ui.columns(5, |cols| {
                    stat_card(&mut cols[0], s.stat_total, total, TEXT_PRIMARY);
                    stat_card(&mut cols[1], s.stat_installed, installed, ACCENT_GREEN);
                    stat_card(&mut cols[2], s.stat_downloadable, downloadable, ACCENT_BLUE);
                    stat_card(&mut cols[3], s.stat_extractable, extractable, ACCENT_VIOLET);
                    stat_card(&mut cols[4], s.stat_not_found, not_found, ACCENT_ROSE);
                });

                // Bannière d'information / résultat
                if let Some((ok, msg)) = self.banner_message.clone() {
                    ui.add_space(8.0);
                    let border_col = if ok { ACCENT_GREEN } else { ACCENT_AMBER };
                    Frame::new()
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0, border_col))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 7))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(msg).color(border_col).size(12.5));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button(s.btn_close).clicked() {
                                            self.banner_message = None;
                                        }
                                    },
                                );
                            });
                        });
                }

                ui.add_space(10.0);

                // 4. Barre de filtres et sélection
                Frame::new()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.search_query)
                                    .hint_text(s.search_hint)
                                    .desired_width(250.0),
                            );

                            egui::ComboBox::from_id_salt("filter_mode")
                                .selected_text(self.filter_mode.label(s))
                                .width(205.0)
                                .show_ui(ui, |ui| {
                                    for mode in [
                                        FilterMode::All,
                                        FilterMode::Missing,
                                        FilterMode::Downloadable,
                                        FilterMode::Extractable,
                                        FilterMode::PartialSubsets,
                                        FilterMode::NotFound,
                                        FilterMode::Installed,
                                    ] {
                                        ui.selectable_value(
                                            &mut self.filter_mode,
                                            mode,
                                            mode.label(s),
                                        );
                                    }
                                });

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.button(s.btn_unselect_all).clicked() {
                                        for f in &mut self.registry.fonts {
                                            f.selected = false;
                                        }
                                    }
                                    if ui.button(s.btn_select_recoverable).clicked() {
                                        for f in &mut self.registry.fonts {
                                            f.selected = f.is_recoverable();
                                        }
                                    }
                                },
                            );
                        });
                    });

                ui.add_space(8.0);

                // 5. Tableau agrégé multi-PDF
                let mut pending_single_action: Option<(BatchAction, usize)> = None;
                let mut pending_web_url: Option<String> = None;

                let table_height = (ui.available_height() - 62.0).max(160.0);
                let total_loaded_pdfs = self.registry.pdf_paths.len();

                Frame::new()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.set_min_height(table_height);

                        let visible_indices: Vec<usize> = self
                            .registry
                            .fonts
                            .iter()
                            .enumerate()
                            .filter(|(_, f)| self.matches_filter(f))
                            .map(|(i, _)| i)
                            .collect();

                        if !self.has_loaded_pdfs() {
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    RichText::new(s.empty_no_pdf)
                                        .color(TEXT_MUTED)
                                        .size(13.5),
                                );
                            });
                        } else if visible_indices.is_empty() {
                            ui.centered_and_justified(|ui| {
                                ui.label(RichText::new(s.empty_no_match).color(TEXT_MUTED));
                            });
                        } else {
                            egui::ScrollArea::vertical()
                                .max_height(table_height - 12.0)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    egui::Grid::new("fonts_table")
                                        .striped(true)
                                        .num_columns(7)
                                        .spacing([12.0, 8.0])
                                        .min_col_width(36.0)
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(s.col_sel).strong().color(TEXT_MUTED),
                                            );
                                            ui.label(
                                                RichText::new(s.col_font)
                                                    .strong()
                                                    .color(TEXT_MUTED),
                                            );
                                            ui.label(
                                                RichText::new(s.col_coverage)
                                                    .strong()
                                                    .color(TEXT_MUTED),
                                            );
                                            ui.label(
                                                RichText::new(s.col_pdfs)
                                                    .strong()
                                                    .color(TEXT_MUTED),
                                            );
                                            ui.label(
                                                RichText::new(s.col_pc_status)
                                                    .strong()
                                                    .color(TEXT_MUTED),
                                            );
                                            ui.label(
                                                RichText::new(s.col_source)
                                                    .strong()
                                                    .color(TEXT_MUTED),
                                            );
                                            ui.label(
                                                RichText::new(s.col_action)
                                                    .strong()
                                                    .color(TEXT_MUTED),
                                            );
                                            ui.end_row();

                                            let busy = self.busy;
                                            for idx in visible_indices {
                                                let font = &mut self.registry.fonts[idx];
                                                let ext_mode = font.extraction_mode();
                                                let vault_cnt = font.vault_candidate_count();
                                                let pdf_cand_cnt = font.pdf_candidate_count();

                                                // 0. Sélection
                                                ui.checkbox(&mut font.selected, "");

                                                // 1. Nom de la police + info-bulle complète
                                                let display = font.display_name();
                                                let mut tip = format!(
                                                    "{}: {}\n{}: {}\n{}: {}",
                                                    s.tip_raw_name,
                                                    font.raw_name,
                                                    s.tip_family,
                                                    font.family,
                                                    s.tip_style,
                                                    font.style
                                                );
                                                if !font.source_pdfs.is_empty() {
                                                    let pdf_names: Vec<String> = font
                                                        .source_pdfs
                                                        .iter()
                                                        .filter_map(|p| {
                                                            p.file_name()
                                                                .and_then(|n| n.to_str())
                                                                .map(str::to_string)
                                                        })
                                                        .collect();
                                                    tip.push_str(&format!(
                                                        "\n{}: {}",
                                                        s.col_pdfs,
                                                        pdf_names.join(", ")
                                                    ));
                                                }
                                                if !font.candidates.is_empty() {
                                                    tip.push_str("\n---");
                                                    for c in &font.candidates {
                                                        tip.push_str(&format!(
                                                            "\n• {} : {} {} ({}% ASCII)",
                                                            c.source_label,
                                                            c.glyph_count,
                                                            s.embed_glyphs,
                                                            c.coverage.basic_ascii_percent()
                                                        ));
                                                    }
                                                }
                                                if let Some(sys) = &font.matched_system_font {
                                                    tip.push_str(&format!(
                                                        "\n{}: {}",
                                                        s.tip_pc_file,
                                                        sys.file_path.display()
                                                    ));
                                                }
                                                if !font.downloaded_files.is_empty() {
                                                    tip.push_str(&format!(
                                                        "\n{}: {}",
                                                        s.tip_downloaded_files,
                                                        font.downloaded_files.len()
                                                    ));
                                                }
                                                ui.label(
                                                    RichText::new(display)
                                                        .strong()
                                                        .color(TEXT_PRIMARY),
                                                )
                                                .on_hover_text(tip);

                                                // 2. Couverture réelle & type
                                                let (cov_text, cov_color) = match ext_mode {
                                                    Some(ExtractionMode::Full) => {
                                                        let glyphs = font.effective_glyph_count();
                                                        let extra = if font
                                                            .can_merge_truetype_subsets()
                                                            && !font.has_complete_single_candidate()
                                                        {
                                                            format!(
                                                                " • {} ({} {}) [{}]",
                                                                s.embed_complete,
                                                                glyphs,
                                                                s.embed_glyphs,
                                                                font.candidates.len()
                                                            )
                                                        } else {
                                                            format!(
                                                                " • {} ({} {})",
                                                                s.embed_complete,
                                                                glyphs,
                                                                s.embed_glyphs
                                                            )
                                                        };
                                                        (
                                                            format!("{}{}", font.font_type, extra),
                                                            TEXT_PRIMARY,
                                                        )
                                                    }
                                                    Some(ExtractionMode::MergedSubset) => {
                                                        let chars =
                                                            font.merged_coverage.total_mapped();
                                                        let pct = font
                                                            .merged_coverage
                                                            .basic_ascii_percent();
                                                        let src_note = if vault_cnt > 0 {
                                                            format!(
                                                                "{} PDF + {} cache",
                                                                pdf_cand_cnt, vault_cnt
                                                            )
                                                        } else {
                                                            format!("{} PDF", font.candidates.len())
                                                        };
                                                        (
                                                            format!(
                                                                "{} ({} • {}% • {})",
                                                                s.embed_subset,
                                                                chars,
                                                                pct,
                                                                src_note
                                                            ),
                                                            ACCENT_VIOLET,
                                                        )
                                                    }
                                                    Some(ExtractionMode::Partial) => {
                                                        let glyphs = font.effective_glyph_count();
                                                        let pct = font
                                                            .merged_coverage
                                                            .basic_ascii_percent();
                                                        (
                                                            format!(
                                                                "{} ({} {} • {}%)",
                                                                s.embed_subset,
                                                                glyphs,
                                                                s.embed_glyphs,
                                                                pct
                                                            ),
                                                            ACCENT_AMBER,
                                                        )
                                                    }
                                                    None => {
                                                        let txt = if font.has_any_embedded_stream {
                                                            format!(
                                                                "{} • {}",
                                                                font.font_type, s.embed_subset
                                                            )
                                                        } else {
                                                            format!(
                                                                "{} • {}",
                                                                font.font_type,
                                                                s.embed_not_embedded
                                                            )
                                                        };
                                                        (txt, TEXT_MUTED)
                                                    }
                                                };
                                                ui.label(RichText::new(cov_text).color(cov_color));

                                                // 3. Présence multi-PDF ("3/5 PDF" ou pages si 1 seul PDF)
                                                let presence_txt = if total_loaded_pdfs > 1 {
                                                    format!(
                                                        "{}/{} PDF",
                                                        font.source_pdfs.len(),
                                                        total_loaded_pdfs
                                                    )
                                                } else {
                                                    font.pages_summary()
                                                };
                                                ui.label(
                                                    RichText::new(presence_txt).color(TEXT_PRIMARY),
                                                );

                                                // 4. Statut sur le PC
                                                let (pc_text, pc_color) = match font.install_status {
                                                    InstallStatus::InstalledExact => {
                                                        (s.pc_installed, ACCENT_GREEN)
                                                    }
                                                    InstallStatus::InstalledFamily => {
                                                        (s.pc_family_only, ACCENT_AMBER)
                                                    }
                                                    InstallStatus::Missing => {
                                                        (s.pc_missing, ACCENT_ROSE)
                                                    }
                                                };
                                                ui.label(
                                                    RichText::new(pc_text).strong().color(pc_color),
                                                );

                                                // 5. Source disponible
                                                if font.install_status
                                                    == InstallStatus::InstalledExact
                                                {
                                                    ui.label(
                                                        RichText::new(s.src_already_on_pc)
                                                            .color(TEXT_MUTED),
                                                    );
                                                } else if let Some(cat) = &font.catalog_match {
                                                    let src_txt = match cat.source {
                                                        SourceKind::GoogleFonts => "Google Fonts",
                                                        SourceKind::FontSquirrel => {
                                                            s.src_fontsquirrel
                                                        }
                                                        SourceKind::OpenSourceMirror => {
                                                            s.src_open_source
                                                        }
                                                        _ => s.src_free_catalog,
                                                    };
                                                    ui.label(
                                                        RichText::new(src_txt)
                                                            .strong()
                                                            .color(ACCENT_BLUE),
                                                    )
                                                    .on_hover_text(format!(
                                                        "{}: {}\n{}",
                                                        s.tip_family,
                                                        cat.catalog_family,
                                                        cat.details
                                                    ));
                                                } else {
                                                    match ext_mode {
                                                        Some(ExtractionMode::Full) => {
                                                            ui.label(
                                                                RichText::new(s.src_extractable_pdf)
                                                                    .strong()
                                                                    .color(ACCENT_VIOLET),
                                                            )
                                                            .on_hover_text(s.tip_extractable_pdf);
                                                        }
                                                        Some(ExtractionMode::MergedSubset) => {
                                                            ui.label(
                                                                RichText::new(s.src_merged_subset)
                                                                    .strong()
                                                                    .color(ACCENT_VIOLET),
                                                            )
                                                            .on_hover_text(s.tip_merged_info);
                                                        }
                                                        Some(ExtractionMode::Partial) => {
                                                            ui.label(
                                                                RichText::new(s.src_partial_subset)
                                                                    .strong()
                                                                    .color(ACCENT_AMBER),
                                                            )
                                                            .on_hover_text(s.tip_partial_warning);
                                                        }
                                                        None => {
                                                            let reason = if font
                                                                .has_any_embedded_stream
                                                            {
                                                                s.tip_not_found_subset
                                                            } else {
                                                                s.tip_not_found_unembedded
                                                            };
                                                            ui.label(
                                                                RichText::new(s.src_not_found)
                                                                    .strong()
                                                                    .color(ACCENT_ROSE),
                                                            )
                                                            .on_hover_text(reason);
                                                        }
                                                    }
                                                }

                                                // 6. Actions multiples par ligne (+ recherche Web systématique sur subsets)
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0;
                                                    if font.install_status
                                                        == InstallStatus::InstalledExact
                                                    {
                                                        ui.label(
                                                            RichText::new("OK")
                                                                .strong()
                                                                .color(ACCENT_GREEN),
                                                        );
                                                    } else if !font.downloaded_files.is_empty() {
                                                        let btn = egui::Button::new(
                                                            RichText::new(s.btn_install)
                                                                .color(Color32::WHITE)
                                                                .size(12.0),
                                                        )
                                                        .fill(ACCENT_GREEN_BTN)
                                                        .corner_radius(CornerRadius::same(6));
                                                        if ui.add_enabled(!busy, btn).clicked() {
                                                            pending_single_action =
                                                                Some((BatchAction::Install, idx));
                                                        }
                                                        // Si la source était partielle, garder Web… accessible
                                                        if !font.can_download_online()
                                                            && matches!(
                                                                ext_mode,
                                                                Some(
                                                                    ExtractionMode::Partial
                                                                        | ExtractionMode::MergedSubset
                                                                )
                                                            )
                                                            && ui
                                                                .button(s.btn_web_short)
                                                                .on_hover_text(s.tip_web_search)
                                                                .clicked()
                                                        {
                                                            pending_web_url =
                                                                Some(build_web_search_url(font));
                                                        }
                                                    } else if font.can_download_online() {
                                                        let btn = egui::Button::new(
                                                            RichText::new(s.btn_download)
                                                                .color(Color32::WHITE)
                                                                .size(12.0),
                                                        )
                                                        .fill(ACCENT_BLUE_BTN)
                                                        .corner_radius(CornerRadius::same(6));
                                                        if ui.add_enabled(!busy, btn).clicked() {
                                                            pending_single_action = Some((
                                                                BatchAction::DownloadOrExtract,
                                                                idx,
                                                            ));
                                                        }
                                                    } else {
                                                        match ext_mode {
                                                            Some(ExtractionMode::Full) => {
                                                                let btn = egui::Button::new(
                                                                    RichText::new(
                                                                        s.btn_extract_full,
                                                                    )
                                                                    .color(Color32::WHITE)
                                                                    .size(12.0),
                                                                )
                                                                .fill(ACCENT_VIOLET_BTN)
                                                                .corner_radius(CornerRadius::same(
                                                                    6,
                                                                ));
                                                                if ui
                                                                    .add_enabled(!busy, btn)
                                                                    .clicked()
                                                                {
                                                                    pending_single_action = Some((
                                                                        BatchAction::ExtractWithMode(
                                                                            ExtractionMode::Full,
                                                                        ),
                                                                        idx,
                                                                    ));
                                                                }
                                                            }
                                                            Some(ExtractionMode::MergedSubset) => {
                                                                let btn = egui::Button::new(
                                                                    RichText::new(
                                                                        s.btn_extract_merge,
                                                                    )
                                                                    .color(Color32::WHITE)
                                                                    .size(12.0),
                                                                )
                                                                .fill(ACCENT_VIOLET_BTN)
                                                                .corner_radius(CornerRadius::same(
                                                                    6,
                                                                ));
                                                                if ui
                                                                    .add_enabled(!busy, btn)
                                                                    .on_hover_text(
                                                                        s.tip_merged_info,
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    pending_single_action = Some((
                                                                        BatchAction::ExtractWithMode(
                                                                            ExtractionMode::MergedSubset,
                                                                        ),
                                                                        idx,
                                                                    ));
                                                                }
                                                                if ui
                                                                    .button(s.btn_web_short)
                                                                    .on_hover_text(s.tip_web_search)
                                                                    .clicked()
                                                                {
                                                                    pending_web_url = Some(
                                                                        build_web_search_url(font),
                                                                    );
                                                                }
                                                            }
                                                            Some(ExtractionMode::Partial) => {
                                                                let btn = egui::Button::new(
                                                                    RichText::new(
                                                                        s.btn_extract_partial,
                                                                    )
                                                                    .color(Color32::WHITE)
                                                                    .size(12.0),
                                                                )
                                                                .fill(ACCENT_AMBER_BTN)
                                                                .corner_radius(CornerRadius::same(
                                                                    6,
                                                                ));
                                                                if ui
                                                                    .add_enabled(!busy, btn)
                                                                    .on_hover_text(
                                                                        s.tip_partial_warning,
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    pending_single_action = Some((
                                                                        BatchAction::ExtractWithMode(
                                                                            ExtractionMode::Partial,
                                                                        ),
                                                                        idx,
                                                                    ));
                                                                }
                                                                if ui
                                                                    .button(s.btn_web_short)
                                                                    .on_hover_text(s.tip_web_search)
                                                                    .clicked()
                                                                {
                                                                    pending_web_url = Some(
                                                                        build_web_search_url(font),
                                                                    );
                                                                }
                                                            }
                                                            None => {
                                                                if ui
                                                                    .button(s.btn_search_web)
                                                                    .on_hover_text(s.tip_web_search)
                                                                    .clicked()
                                                                {
                                                                    pending_web_url = Some(
                                                                        build_web_search_url(font),
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    }
                                                });

                                                ui.end_row();
                                            }
                                        });
                                });
                        }
                    });

                ui.add_space(8.0);

                // 6. Barre dossier de téléchargement + actions groupées
                Frame::new()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(s.label_folder).strong().color(TEXT_MUTED));
                            let mut dir_str = self.download_dir.to_string_lossy().to_string();
                            ui.add_enabled(
                                false,
                                egui::TextEdit::singleline(&mut dir_str).desired_width(290.0),
                            );

                            if ui
                                .add_enabled(!self.busy, egui::Button::new(s.btn_browse))
                                .clicked()
                            {
                                if let Some(chosen) = rfd::FileDialog::new()
                                    .set_title(s.dialog_pick_folder)
                                    .set_directory(&self.download_dir)
                                    .pick_folder()
                                {
                                    self.download_dir = chosen;
                                    self.save_settings();
                                }
                            }
                            if ui.button(s.btn_open_folder).clicked() {
                                let _ = std::fs::create_dir_all(&self.download_dir);
                                let _ = open::that(&self.download_dir);
                            }

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let has_pdfs = self.has_loaded_pdfs();

                                    let install_btn = egui::Button::new(
                                        RichText::new(s.btn_install_selected)
                                            .strong()
                                            .color(Color32::WHITE),
                                    )
                                    .fill(ACCENT_GREEN_BTN)
                                    .corner_radius(CornerRadius::same(7))
                                    .min_size(Vec2::new(142.0, 30.0));
                                    if ui
                                        .add_enabled(!self.busy && has_pdfs, install_btn)
                                        .clicked()
                                    {
                                        let indices = self.selected_recoverable_indices(true);
                                        if indices.is_empty() {
                                            self.banner_message =
                                                Some((false, s.msg_select_for_install.to_string()));
                                        } else {
                                            self.start_batch_action(
                                                BatchAction::Install,
                                                indices,
                                                ctx,
                                            );
                                        }
                                    }

                                    let dl_btn = egui::Button::new(
                                        RichText::new(s.btn_download_selected)
                                            .strong()
                                            .color(Color32::WHITE),
                                    )
                                    .fill(ACCENT_BLUE_BTN)
                                    .corner_radius(CornerRadius::same(7))
                                    .min_size(Vec2::new(160.0, 30.0));
                                    if ui
                                        .add_enabled(!self.busy && has_pdfs, dl_btn)
                                        .clicked()
                                    {
                                        let indices = self.selected_recoverable_indices(false);
                                        if indices.is_empty() {
                                            self.banner_message = Some((
                                                false,
                                                s.msg_select_for_download.to_string(),
                                            ));
                                        } else {
                                            self.start_batch_action(
                                                BatchAction::DownloadOrExtract,
                                                indices,
                                                ctx,
                                            );
                                        }
                                    }
                                },
                            );
                        });
                    });

                if let Some((act, idx)) = pending_single_action {
                    self.start_batch_action(act, vec![idx], ctx);
                }
                if let Some(url) = pending_web_url {
                    let _ = open::that(url);
                }
            });
    }
}

fn save_color_image_png(image: &egui::ColorImage, path: &PathBuf) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let w = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, image.size[0] as u32, image.size[1] as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    let rgba: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
    writer.write_image_data(&rgba).map_err(|e| e.to_string())
}

fn stat_card(ui: &mut egui::Ui, label: &str, value: usize, accent: Color32) {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(value.to_string())
                    .size(20.0)
                    .strong()
                    .color(accent),
            );
            ui.label(RichText::new(label).size(11.0).color(TEXT_MUTED));
        });
}

fn apply_custom_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_APP;
    visuals.panel_fill = BG_APP;
    visuals.extreme_bg_color = BG_LOG;
    visuals.faint_bg_color = Color32::from_rgb(23, 32, 51);
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(51, 65, 85);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(51, 65, 85);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(71, 85, 105);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(71, 85, 105);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    visuals.widgets.active.bg_fill = Color32::from_rgb(30, 41, 59);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.selection.bg_fill = Color32::from_rgb(30, 58, 95);
    ctx.set_visuals_of(egui::Theme::Dark, visuals.clone());
    ctx.set_visuals_of(egui::Theme::Light, visuals);
}

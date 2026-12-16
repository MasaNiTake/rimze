use eframe::egui;
use std::collections::HashMap;
use std::{path::PathBuf, sync::Arc};
use tokio::runtime;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use tracing_subscriber::EnvFilter;

mod content;
mod settings;
mod thumbnail;
mod view;

use content::{CacheKey, ComicFile, FileExtension, FileType, ImageExtension};
use view::UiCommand;

/// アプリケーションのエントリーポイント。
/// Eguiアプリケーションを初期化し、実行します。
fn main() -> Result<(), eframe::Error> {
    // RUST_LOG 環境変数でログレベルを調整可能にする。
    // 未設定時のデフォルトは INFO レベルとする。
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .try_init()
        .expect("トレーシング・サブスクライバーの初期化に失敗しました");

    info!("RIMZE を起動します");

    // Eframeのネイティブオプションを設定します。
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([800.0, 600.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    // Eframeアプリケーションを実行します。
    eframe::run_native(
        "Image viewer",
        options,
        Box::new(|cc| Ok(Box::new(MyApp::new(cc)) as Box<dyn eframe::App>)),
    )
}

/// アプリケーションのメイン状態を保持する構造体です。
struct MyApp {
    dropped_files: Vec<egui::DroppedFile>,
    content_file: Option<content::ComicFile>,
    current_image_handle: Option<egui::TextureHandle>,
    sort_files: content::SortType,
    sort_order: content::SortOrder,
    directory: Option<content::Directory>,
    parent_directory: Option<content::Directory>,
    /// 兄弟ディレクトリ（親ディレクトリ内の他のディレクトリ）の内容。
    /// プリフェッチでディレクトリ境界をまたぐために、親ディレクトリの
    /// 前後ディレクトリのファイルリスト・エントリ名リストを保持する。
    /// キーはディレクトリパス。
    sibling_directories: HashMap<PathBuf, content::Directory>,
    max_load_use_memory: usize,
    tokio_rt: Arc<runtime::Runtime>,
    comic_loader: Arc<content::ComicLoader>,
    // UI スレッドからは try_lock、非同期タスクからは lock().await で取得するため tokio::sync::Mutex を使用。
    image_cache: Arc<tokio::sync::Mutex<content::ImageCache>>,
    current_page_index: usize,
    current_directory_path: Option<PathBuf>,
    ui_state: view::ComicViewerUI,
    update_tx: mpsc::Sender<UiUpdateMsg>,
    update_rx: mpsc::Receiver<UiUpdateMsg>,
    last_error: Option<String>,
    is_pointer_over_central_panel: bool,
    thumbnail_worker: Arc<thumbnail::ThumbnailWorker>,
    app_settings: settings::AppSettings,
    file_filter: String,
    /// キャッシュ使用量ログの最終出力時刻。約1秒に1回の出力に間引きするために使用。
    last_cache_log: std::time::Instant,
    /// D&D/ファイルオープン直後の「最初の1ページ表示待ち」コンテキスト。
    ///
    /// 最初の [`UiUpdateMsg::ImageLoaded`] 受信時に、ライブラリ一覧取得と
    /// 隣接ページのプリフェッチを遅延起動する（最初の1ページの表示を最優先するため）。
    /// `(container_path, needs_reload)` を保持する。
    pending_initial_display: Option<(PathBuf, bool)>,
    /// バックグラウンド重タスク（エントリ取得・プリフェッチ）の世代カウンタ。
    ///
    /// ユーザーが新しいファイルを選択するたびにインクリメントする。
    /// 投入済みのバックグラウンドタスクは [`content::TaskGuard`] で自らの世代を
    /// 検査し、古い世代なら中断する（選択ファイルの読込・表示を最優先するため）。
    background_generation: Arc<std::sync::atomic::AtomicU64>,
    /// エントリ取得（`get_file_entries`）のグローバル同時実行数上限を制御するセマフォ。
    ///
    /// 全 ZIP を一括で spawn_blocking すると blocking プールとディスク I/O が飽和し、
    /// 選択ファイルの読込が遅延するため、並列度を制限して読込用スレッドを確保する。
    file_entries_semaphore: Arc<tokio::sync::Semaphore>,
    /// プリフェッチ読込のグローバル同時実行数上限を制御するセマフォ。
    prefetch_semaphore: Arc<tokio::sync::Semaphore>,
}

/// エントリ取得（`get_file_entries`）のグローバル同時実行数上限。
const FILE_ENTRIES_CONCURRENCY: usize = 4;
/// プリフェッチ読込のグローバル同時実行数上限。
const PREFETCH_CONCURRENCY: usize = 4;

// UI構築のために必要なアプリケーション状態をまとめた構造体
pub struct ComicViewerAppState<'a> {
    pub content_file: &'a mut Option<content::ComicFile>,
    pub current_image_handle: &'a mut Option<egui::TextureHandle>,
    pub sort_files: &'a mut content::SortType,
    pub sort_order: &'a mut content::SortOrder,
    pub max_load_use_memory: &'a mut usize,
    pub directory: &'a Option<content::Directory>,
    pub current_page_index: &'a mut usize,
    pub is_pointer_over_central_panel: &'a mut bool,
    pub file_filter: &'a mut String,
    pub language: &'a mut settings::Language,
    /// 設定 UI のキャッシュサイズスライダーの上限（MB）。
    pub max_cache_mb_upper_limit: usize,
}

/// UIの更新メッセージを定義します。
pub enum UiUpdateMsg {
    ComicFileLoaded(content::ComicFile, InitialPage),
    DirectoryLoaded(content::Directory),
    ParentDirectoryLoaded(content::Directory),
    ImageLoaded(egui::ColorImage),
    DirectoryChanged(content::Directory),
    DirectoryChangedFromDrop(content::Directory),
    /// ファイルダイアログで選択されたファイルを開く。
    FilePicked(PathBuf),
    /// ディレクトリ内各 ZIP ファイルのエントリ名リストがバックグラウンド取得完了した。
    /// `(ディレクトリパス, 各ファイルのエントリ名リスト)`
    FileEntriesUpdated(PathBuf, Arc<Vec<Vec<String>>>),
    /// 兄弟ディレクトリの内容がバックグラウンド取得完了した。
    SiblingDirectoryLoaded(content::Directory),
    Error(String),
}

/// 読み込み後の初期ページ指定
#[derive(Clone, Copy)]
pub enum InitialPage {
    First,
    Last,
}

/// UI 更新チャネルのバッファ容量。
///
/// UI↔非同期タスク間通信用の `tokio::sync::mpsc` チャネルの容量。
/// UI スレッドは毎フレーム `try_recv` で受信するため、十分な余裕を持たせる。
const UI_UPDATE_CHANNEL_CAPACITY: usize = 256;

impl eframe::App for MyApp {
    /// アプリケーションのUIを構築します。
    ///
    /// eframe 0.34+ では `fn ui` が推奨エントリポイントです（`fn update` は非推奨）。
    /// ルートパネルは `show_inside(ui)` で配置します。`ctx` は `ui.ctx()` から取得します。
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let mut app_state = ComicViewerAppState {
            content_file: &mut self.content_file,
            current_image_handle: &mut self.current_image_handle,
            sort_files: &mut self.sort_files,
            sort_order: &mut self.sort_order,
            max_load_use_memory: &mut self.max_load_use_memory,
            directory: &self.directory,
            current_page_index: &mut self.current_page_index,
            is_pointer_over_central_panel: &mut self.is_pointer_over_central_panel,
            file_filter: &mut self.file_filter,
            language: &mut self.app_settings.language,
            max_cache_mb_upper_limit: self.app_settings.max_cache_mb_upper_limit,
        };

        let commands = self.ui_state.build_ui(ui, frame, &mut app_state);
        for command in commands {
            self.handle_ui_command(command);
        }

        self.ui_file_drag_and_drop(&ctx);
        self.handle_image_navigation(&ctx);

        while let Ok(msg) = self.update_rx.try_recv() {
            match msg {
                UiUpdateMsg::ComicFileLoaded(comic_file, initial_page) => {
                    debug!("Comic file loaded: {:?}", comic_file.path);
                    self.last_error = None;
                    self.open_comic_file(comic_file, initial_page);
                }
                UiUpdateMsg::DirectoryLoaded(directory) => {
                    debug!("Directory loaded: {:?}", directory.path);
                    self.directory = Some(directory);
                    // 現在のディレクトリが変わったので兄弟ディレクトリキャッシュをクリアする。
                    self.sibling_directories.clear();
                    // ディレクトリ一覧の再取得後、サムネイル生成のフォーカスを現在開いている
                    // ファイル位置へ再設定する（new_list はフォーカスを先頭にリセットするため、
                    // 新規 D&D 時にも現在位置中心の生成順に並べ替える）。
                    self.update_thumbnail_focus();
                    // 兄弟ディレクトリの読み込みを試みる（親ディレクトリが既にあれば即開始）。
                    self.try_load_sibling_directories();
                    // ディレクトリ一覧取得完了後、現在のページの隣接画像をプリフェッチする。
                    if let Some(key) = self.current_cache_key() {
                        self.update_cache_and_prefetch(&key);
                    }
                }
                UiUpdateMsg::ParentDirectoryLoaded(directory) => {
                    debug!("Parent directory loaded: {:?}", directory.path);
                    self.parent_directory = Some(directory);
                    // 親ディレクトリ取得完了後、兄弟ディレクトリの読み込みを開始する。
                    self.try_load_sibling_directories();
                }
                UiUpdateMsg::ImageLoaded(color_image) => {
                    self.last_error = None;
                    self.current_image_handle = Some(ctx.load_texture(
                        "current_image",
                        color_image,
                        egui::TextureOptions::default(),
                    ));
                    // D&D/オープン直後の最初の1ページ表示完了後、ライブラリ一覧取得と
                    // 隣接ページのプリフェッチを遅延起動する（最初の1ページ表示を最優先）。
                    if let Some((container_path, needs_reload)) =
                        self.pending_initial_display.take()
                    {
                        debug!(
                            "最初の1ページ表示完了。ライブラリ一覧取得とプリフェッチを開始: {:?}",
                            container_path
                        );
                        if needs_reload {
                            self.load_directory_content(container_path.clone(), false);
                            if let Some(parent_path) = container_path.parent() {
                                self.load_directory_content(parent_path.to_path_buf(), true);
                            } else {
                                self.parent_directory = None;
                            }
                        }
                        // 隣接ページのプリフェッチ（現在のページを起点に計算）
                        if let Some(key) = self.current_cache_key() {
                            self.update_cache_and_prefetch(&key);
                        }
                        // 選択ファイルの表示が完了したため、一時停止していたサムネイル生成を
                        // 再開する（サムネイルが未生成のファイルでも表示が最優先される）。
                        self.thumbnail_worker.resume();
                    }
                }
                UiUpdateMsg::DirectoryChanged(directory) => {
                    debug!("Directory changed: {:?}", directory.path);
                    self.directory = Some(directory);
                }
                UiUpdateMsg::DirectoryChangedFromDrop(directory) => {
                    debug!("Directory changed from drop: {:?}", directory.path);
                    self.directory = Some(directory);
                    if let Some(dir) = &self.directory {
                        if let Some(first_file) = dir.files.iter().find(|path| {
                            let ext = path
                                .extension()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .to_lowercase();
                            ImageExtension::from_str(&ext).is_some()
                        }) {
                            debug!("Auto-opening first file in new directory: {:?}", first_file);
                            self.open_new_file(first_file.clone());
                        } else {
                            debug!("No image or zip files found in directory");
                        }
                    }
                }
                UiUpdateMsg::FileEntriesUpdated(dir_path, file_entries) => {
                    debug!("File entries updated: {:?}", dir_path);
                    let mut updated = false;
                    // 現在のディレクトリ
                    if let Some(dir) = &mut self.directory {
                        if dir.path == dir_path {
                            dir.file_entries = file_entries.clone();
                            updated = true;
                        }
                    }
                    // 親ディレクトリ
                    if let Some(dir) = &mut self.parent_directory {
                        if dir.path == dir_path {
                            dir.file_entries = file_entries.clone();
                            updated = true;
                        }
                    }
                    // 兄弟ディレクトリ
                    for sibling in self.sibling_directories.values_mut() {
                        if sibling.path == dir_path {
                            sibling.file_entries = file_entries.clone();
                            updated = true;
                        }
                    }
                    // file_entries 更新後にプリフェッチを再トリガー
                    // （取得前は別 ZIP のエントリ名が分からずスキップされていたため）。
                    if updated {
                        if let Some(key) = self.current_cache_key() {
                            self.update_cache_and_prefetch(&key);
                        }
                    }
                }
                UiUpdateMsg::SiblingDirectoryLoaded(directory) => {
                    debug!("Sibling directory loaded: {:?}", directory.path);
                    self.sibling_directories.insert(directory.path.clone(), directory);
                    // 兄弟ディレクトリの内容が取得できたらプリフェッチを再トリガー。
                    if let Some(key) = self.current_cache_key() {
                        self.update_cache_and_prefetch(&key);
                    }
                }
                UiUpdateMsg::FilePicked(path) => {
                    debug!("File picked: {:?}", path);
                    // 選択されたファイルの親ディレクトリを次回の初期表示先として記憶
                    self.ui_state.last_open_dir = path.parent().map(|p| p.to_path_buf());
                    // last_open_dir の更新を設定ファイルへ永続化
                    self.update_and_save_settings();
                    // ファイルを開く（同期 OpenFileDialog 時の処理順序を再現）
                    self.open_new_file(path);
                }
                UiUpdateMsg::Error(err_msg) => {
                    eprintln!("Error: {}", err_msg);
                    self.last_error = Some(err_msg);
                }
            }
        }
        // 約1秒に1回、キャッシュ使用量を debug ログ出力する。
        // 更新ループは高頻度で呼ばれるため、負荷を抑えるために間引きを行う。
        // ※プロセス全体の RSS は `top` コマンド等で確認可能なため、ここでは出力しない。
        if self.last_cache_log.elapsed() >= std::time::Duration::from_secs(1) {
            self.last_cache_log = std::time::Instant::now();
            // UI スレッド（同期コンテキスト）から呼ばれるため try_lock を使用。
            // ロック取得失敗時はそのフレームのログ出力をスキップする（表示には影響しない）。
            if let Ok(cache) = self.image_cache.try_lock() {
                let cache_mb = cache.current_memory_usage() / 1024 / 1024;
                debug!("Cache usage: {} MB", cache_mb);
            }
        }

        if let Some(error) = &self.last_error {
            egui::Area::new("error_toast".into())
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -20.0))
                .show(&ctx, |ui| {
                    let frame = egui::Frame::popup(ui.style());
                    frame.show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(error).color(ui.style().visuals.error_fg_color),
                        );
                    });
                });
        }
    }
}

impl Drop for MyApp {
    fn drop(&mut self) {
        self.thumbnail_worker.stop();
    }
}

/// バックグラウンドタスクを起動し、panic 時にログ出力する監視付き spawn。
///
/// `tokio_rt.spawn(task)` の戻り値の [`tokio::task::JoinHandle`] を監視し、
/// タスクが panic して join エラーになった場合に `tracing::error!` で記録します。
fn spawn_tracked<F>(tokio_rt: &tokio::runtime::Runtime, task: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let handle = tokio_rt.spawn(task);
    tokio_rt.spawn(async move {
        if let Err(join_err) = handle.await {
            tracing::error!("バックグラウンドタスクがパニックしました: {join_err}");
        }
    });
}

impl MyApp {
    fn update_and_save_settings(&mut self) {
        self.app_settings.sort_files = self.sort_files.clone();
        self.app_settings.sort_order = self.sort_order.clone();
        self.app_settings.max_load_use_memory = self.max_load_use_memory;
        self.app_settings.last_open_dir = self.ui_state.last_open_dir.clone();
        self.app_settings.save();
    }
}

impl MyApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (update_tx, update_rx) = mpsc::channel(UI_UPDATE_CHANNEL_CAPACITY);

        egui_extras::install_image_loaders(&cc.egui_ctx);

        let app_settings = settings::AppSettings::load();

        let mut fonts = egui::FontDefinitions::default();
        let font_filename = app_settings
            .font_name
            .as_deref()
            .unwrap_or("PlemolJPConsoleNF-Regular.ttf");

        // 検索するパスのリスト
        let mut potential_font_paths = vec![
            std::path::PathBuf::from("fonts").join(font_filename), // CWD/fonts/
        ];

        // 実行ファイルがあるディレクトリの fonts/ フォルダも確認
        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(exe_dir) = exe_path.parent() {
                potential_font_paths.push(exe_dir.join("fonts").join(font_filename));
            }
        }

        // 設定ディレクトリの fonts/ フォルダも確認
        if let Some(config_dir) = settings::AppSettings::get_config_dir() {
            potential_font_paths.push(config_dir.join("fonts").join(font_filename));
        }

        let mut font_loaded = false;
        for path in potential_font_paths {
            if path.exists() {
                if let Ok(font_data) = std::fs::read(&path) {
                    debug!("Found font at {:?}", path);
                    fonts.font_data.insert(
                        "ja_font".to_owned(),
                        Arc::new(egui::FontData::from_owned(font_data)),
                    );

                    // `egui::FontDefinitions::default()` は Proportional/Monospace の両キーを
                    // 必ず保持するが、安全のため `if let Some` で存在確認してから挿入する。
                    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                        family.insert(0, "ja_font".to_owned());
                    }
                    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                        family.push("ja_font".to_owned());
                    }
                    font_loaded = true;
                    break;
                }
            }
        }

        if font_loaded {
            cc.egui_ctx.set_fonts(fonts);
        } else {
            debug!("Japanese font (PlemolJP) not found. Using default fonts.");
        }

        // MyApp::new は Result を返さないため ? 伝播できず、起動時1回の致命的失敗として
        // 理由明記 expect で構築する（Agents.md: "Minimize unwrap/expect" の例外運用）。
        let tokio_rt = Arc::new(
            runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("Tokioマルチスレッドランタイムの構築に失敗しました"),
        );
        let max_memory_usage = app_settings.max_load_use_memory;
        let image_cache = Arc::new(tokio::sync::Mutex::new(content::ImageCache::new(
            max_memory_usage,
        )));
        let comic_loader = Arc::new(content::ComicLoader::new());

        Self {
            dropped_files: Default::default(),
            content_file: None,
            current_image_handle: None,
            sort_files: app_settings.sort_files.clone(),
            sort_order: app_settings.sort_order.clone(),
            directory: None,
            parent_directory: None,
            max_load_use_memory: max_memory_usage,
            tokio_rt: tokio_rt.clone(),
            comic_loader,
            image_cache,
            current_page_index: 0,
            current_directory_path: None,
            ui_state: view::ComicViewerUI::new(app_settings.last_open_dir.clone()),
            update_tx,
            update_rx,
            last_error: None,
            is_pointer_over_central_panel: false,
            thumbnail_worker: Arc::new(thumbnail::ThumbnailWorker::spawn(&tokio_rt)),
            app_settings,
            file_filter: String::new(),
            last_cache_log: std::time::Instant::now(),
            pending_initial_display: None,
            sibling_directories: HashMap::new(),
            background_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            file_entries_semaphore: Arc::new(tokio::sync::Semaphore::new(FILE_ENTRIES_CONCURRENCY)),
            prefetch_semaphore: Arc::new(tokio::sync::Semaphore::new(PREFETCH_CONCURRENCY)),
        }
    }

    /// UIから発行されたコマンドを処理します。
    fn handle_ui_command(&mut self, command: UiCommand) {
        match command {
            UiCommand::OpenFileDialog => {
                // ダイアログ構築に必要な情報を事前に取得（spawn クロージャは self にアクセス不可）
                let tx = self.update_tx.clone();
                let initial_dir = self
                    .ui_state
                    .last_open_dir
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("/"));
                // 非同期タスク内で UI スレッドをブロックせずダイアログを表示する。
                // 選択結果は UiUpdateMsg::FilePicked メッセージで UI スレッドに通知する。
                let extensions: Vec<&'static str> = FileExtension::as_slice()
                    .iter()
                    .map(|ext| ext.as_str())
                    .collect();
                spawn_tracked(&self.tokio_rt, async move {
                    let file_handle = rfd::AsyncFileDialog::new()
                        .add_filter("Image Files", &extensions)
                        .set_directory(&initial_dir)
                        .pick_file()
                        .await;
                    if let Some(handle) = file_handle {
                        let path: PathBuf = handle.path().to_path_buf();
                        let _ = tx.try_send(UiUpdateMsg::FilePicked(path));
                    }
                });
            }
            UiCommand::OpenFile(path) => {
                self.load_and_open_path(path, InitialPage::First);
            }
            UiCommand::CloseFile => {
                self.content_file = None;
                self.current_image_handle = None;
                self.directory = None;
                self.parent_directory = None;
            }
            UiCommand::SetSortAndOrder(sort_type, sort_order) => {
                self.sort_files = sort_type;
                self.sort_order = sort_order;
                self.update_and_save_settings();
                if let Some(path) = self.current_directory_path.clone() {
                    self.load_directory_content(path, false);
                }
            }
            UiCommand::ChangePage(new_page) => {
                if self.current_page_index != new_page {
                    self.current_page_index = new_page;
                    self.load_image_for_display();
                }
            }
            UiCommand::SetMaxMemory(bytes) => {
                self.max_load_use_memory = bytes;
                // UI スレッドから呼ばれるため try_lock を使用。
                // ロック取得失敗時はデバッグログを出力し、次フレーム以降で再試行の余地を残す。
                match self.image_cache.try_lock() {
                    Ok(mut cache) => cache.set_max_memory_usage(bytes),
                    Err(e) => debug!(
                        "image_cache の try_lock に失敗したため set_max_memory_usage をスキップします: {}",
                        e
                    ),
                }
                self.update_and_save_settings();
            }
            UiCommand::SetLanguage(lang) => {
                self.app_settings.language = lang;
                self.update_and_save_settings();
            }
        }
    }

    /// ファイルのドラッグ＆ドロップUIを処理します。
    fn ui_file_drag_and_drop(&mut self, ctx: &egui::Context) {
        use egui::{Align2, Color32, Id, LayerId, Order, TextStyle};

        if !ctx.input(|i| i.raw.hovered_files.is_empty()) {
            let text = ctx.input(|i| {
                let mut text = "Dropping files:\n".to_owned();
                for file in &i.raw.hovered_files {
                    if let Some(path) = &file.path {
                        use std::fmt::Write as _;
                        write!(text, "\n{}", path.display()).ok();
                    } else if !file.mime.is_empty() {
                        text += &file.mime;
                    } else {
                        text += "\n???";
                    }
                }
                text
            });
            let painter =
                ctx.layer_painter(LayerId::new(Order::Foreground, Id::new("file_drop_target")));
            let screen_rect = ctx.viewport_rect();
            painter.rect_filled(screen_rect, 0.0, Color32::from_black_alpha(192));
            painter.text(
                screen_rect.center(),
                Align2::CENTER_CENTER,
                text,
                TextStyle::Heading.resolve(&ctx.global_style()),
                Color32::WHITE,
            );
        }
        if !ctx.input(|i| i.raw.dropped_files.is_empty()) {
            self.dropped_files = ctx.input(|i| i.raw.dropped_files.clone());
            if let Some(file) = self.dropped_files.first() {
                if let Some(path) = &file.path {
                    if path.is_dir() {
                        debug!("Dropped directory: {:?}", path);
                        self.current_directory_path = Some(path.clone());

                        // ディレクトリを読み込んで自動オープンをトリガーするタスクを生成します。
                        let comic_loader = self.comic_loader.clone();
                        let tx = self.update_tx.clone();
                        let sort_type = self.sort_files.clone();
                        let sort_order = self.sort_order.clone();
                        let path_clone = path.clone();
                        spawn_tracked(&self.tokio_rt, async move {
                            match comic_loader
                                .list_directory_paths(&path_clone, &sort_type, &sort_order)
                                .await
                            {
                                Ok(paths) => {
                                    let file_count = paths.len();
                                    let dir = content::Directory {
                                        path: path_clone,
                                        files: Arc::new(paths),
                                        file_entries: Arc::new(vec![Vec::new(); file_count]),
                                    };
                                    // このアクションに対応する特定のメッセージを送信します。
                                    let _ = tx.try_send(UiUpdateMsg::DirectoryChangedFromDrop(dir));
                                }
                                Err(e) => {
                                    let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                                }
                            }
                        });
                    } else {
                        // 画像ファイルの場合は直接開く
                        let ext = path
                            .extension()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_lowercase();
                        if ImageExtension::from_str(&ext).is_some() {
                            debug!("Dropped image file: {:?}", path);
                            self.open_new_file(path.clone());
                        } else if FileExtension::from_str(&ext)
                            .is_some_and(|ext| ext == FileExtension::Zip)
                        {
                            // ZIPファイルは直接開く
                            debug!("Dropped zip file: {:?}", path);
                            self.open_new_file(path.clone());
                        } else {
                            debug!("Dropped unsupported file: {:?}", path);
                        }
                    }
                }
            }
        }
    }

    fn handle_image_navigation(&mut self, ctx: &egui::Context) {
        let scroll_delta: f32 = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| {
                    if let egui::Event::MouseWheel { delta, .. } = e {
                        Some(delta.y)
                    } else {
                        None
                    }
                })
                .sum()
        });
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight))
            || (self.is_pointer_over_central_panel && scroll_delta < 0.0)
        {
            self.show_next_content();
        }
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft))
            || (self.is_pointer_over_central_panel && scroll_delta > 0.0)
        {
            self.show_previous_content();
        }
    }

    /// ドラッグ＆ドロップによって新しいファイルをオープンする処理を行います。
    fn open_new_file(&mut self, path: PathBuf) {
        // UI スレッドから呼ばれるため try_lock を使用。
        // ロック取得失敗時はスキップ（新しいファイル読込時にキャッシュが再構築されるため実害は限定的）。
        if let Ok(mut cache) = self.image_cache.try_lock() {
            cache.clear();
        }
        self.content_file = None;
        self.directory = None;
        self.parent_directory = None;
        self.current_image_handle = None;
        self.load_and_open_path(path, InitialPage::First);
    }

    /// パスからファイルを読み込んで開く処理を共通化
    fn load_and_open_path(&self, path: PathBuf, initial_page: InitialPage) {
        let comic_loader = self.comic_loader.clone();
        let tx = self.update_tx.clone();
        let sort_type = self.sort_files.clone();
        let sort_order = self.sort_order.clone();

        spawn_tracked(&self.tokio_rt, async move {
            let metadata_result = tokio::fs::metadata(&path).await;

            let is_dir = if let Ok(metadata) = metadata_result {
                metadata.is_dir()
            } else {
                let _ = tx.try_send(UiUpdateMsg::Error(format!(
                    "Failed to get metadata for {:?}",
                    path
                )));
                return;
            };

            if is_dir {
                // ディレクトリです。内容をリストアップし、最初または最後の画像ファイルを開きます。
                match comic_loader
                    .list_directory_paths(&path, &sort_type, &sort_order)
                    .await
                {
                    Ok(paths) => {
                        let file_to_open = match initial_page {
                            InitialPage::First => paths.iter().find(|p| {
                                ImageExtension::from_str(
                                    p.extension().and_then(|s| s.to_str()).unwrap_or(""),
                                )
                                .is_some()
                            }),
                            InitialPage::Last => paths.iter().rfind(|p| {
                                ImageExtension::from_str(
                                    p.extension().and_then(|s| s.to_str()).unwrap_or(""),
                                )
                                .is_some()
                            }),
                        };

                        if let Some(p) = file_to_open {
                            // 画像ファイルが見つかりました。読み込みます。
                            match comic_loader.load_comic_file(p.clone()).await {
                                Ok(comic_file) => {
                                    let _ = tx.try_send(UiUpdateMsg::ComicFileLoaded(
                                        comic_file,
                                        initial_page,
                                    ));
                                }
                                Err(e) => {
                                    let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                                }
                            }
                        } else {
                            // ディレクトリ内に画像ファイルがありません。ディレクトリ自体を読み込みます。
                            let file_count = paths.len();
                            let dir = content::Directory {
                                path,
                                files: Arc::new(paths),
                                file_entries: Arc::new(vec![Vec::new(); file_count]),
                            };
                            let _ = tx.try_send(UiUpdateMsg::DirectoryLoaded(dir));
                        }
                    }
                    Err(e) => {
                        let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                    }
                }
            } else {
                // ファイルです。
                match comic_loader.load_comic_file(path).await {
                    Ok(comic_file) => {
                        let _ = tx.try_send(UiUpdateMsg::ComicFileLoaded(comic_file, initial_page));
                    }
                    Err(e) => {
                        let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                    }
                }
            }
        });
    }

    /// 指定されたComicFileを開き、表示の準備をします。
    fn open_comic_file(&mut self, file: ComicFile, initial_page: InitialPage) {
        debug!("Opening comic file: {:?}", file.path);
        let path = file.path.clone();

        self.current_page_index = match initial_page {
            InitialPage::First => 0,
            InitialPage::Last => match &file.file_type {
                FileType::Zip(zip_file) => zip_file.entries.len().saturating_sub(1),
                _ => 0,
            },
        };
        self.content_file = Some(file);

        let container_path = if path.is_dir() {
            path.clone()
        } else {
            path.parent().unwrap_or(&path).to_path_buf()
        };

        let needs_reload = self
            .directory
            .as_ref()
            .map_or(true, |d| d.path != container_path);

        // 最初の1ページ表示を最優先するため、ライブラリ一覧取得（サムネイル生成含む）と
        // 隣接ページのプリフェッチを、最初の ImageLoaded 受信時まで遅延させる。
        // load_image_for_display 内の update_cache_and_prefetch も初回時はスキップされる。
        self.pending_initial_display = Some((container_path.clone(), needs_reload));
        // 選択したファイルの読込・表示をまっさきに行うため、最初の1ページ表示の完了まで
        // ThumbnailWorker のサムネイル生成も一時停止する（サムネイルが未生成のファイルを
        // 選んでも表示が遅れないようにする）。
        self.thumbnail_worker.pause();
        // さらに、投入済みのバックグラウンド重タスク（エントリ取得・プリフェッチ）の
        // 世代を上げて中断させる。これらは spawn_blocking プールとディスク I/O を占有し、
        // 選択ファイルの読込を遅らせるため、pause だけでは不十分。
        self.background_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if needs_reload {
            debug!(
                "Directory has changed to {:?}. Deferring file list load until first page is shown.",
                container_path
            );
            self.current_directory_path = Some(container_path.clone());
        } else {
            debug!(
                "Staying in the same directory ({:?}). No reload needed.",
                container_path
            );
            // 同じディレクトリの場合、サムネイルのフォーカスは即座に設定（軽い処理のため
            // 最初の1ページ表示に影響しない）。load_directory_content は不要。
            self.update_thumbnail_focus();
        }

        self.load_image_for_display();
    }

    /// 指定されたディレクトリの内容を非同期でロードします。
    fn load_directory_content(&self, path: PathBuf, is_parent: bool) {
        let comic_loader = self.comic_loader.clone();
        let tx = self.update_tx.clone();
        let sort_type = self.sort_files.clone();
        let sort_order = self.sort_order.clone();

        let thumbnail_worker = self.thumbnail_worker.clone();
        let path_clone_outer = path.clone();

        // エントリ取得の中断判定ガードと同時実行制限セマフォ。
        // ユーザーが新しいファイルを選択したら残りの投入を打ち切り、
        // 打ち切り後の結果（長さが paths と一致しない）も反映しない。
        let file_entries_guard = content::TaskGuard::new(
            self.background_generation.clone(),
            self.background_generation
                .load(std::sync::atomic::Ordering::Acquire),
        );
        let file_entries_semaphore = self.file_entries_semaphore.clone();

        spawn_tracked(&self.tokio_rt, async move {
            match comic_loader
                .list_directory_paths(&path_clone_outer, &sort_type, &sort_order)
                .await
            {
                Ok(paths) => {
                    debug!("Loaded directory: {:?}", path_clone_outer);

                    // 親ディレクトリでない場合、サムネイル生成を開始します
                    if !is_parent {
                        thumbnail_worker.new_list(paths.clone());
                    }

                    // 即座に DirectoryLoaded を送信（file_entries は空）。
                    // UI 側でファイル一覧を即時表示できるようにするため、
                    // 各 ZIP のエントリ名リスト取得は後でバックグラウンドに行う。
                    let file_count = paths.len();
                    let dir = content::Directory {
                        path: path_clone_outer.clone(),
                        files: Arc::new(paths.clone()),
                        file_entries: Arc::new(vec![Vec::new(); file_count]),
                    };
                    let msg = if is_parent {
                        UiUpdateMsg::ParentDirectoryLoaded(dir)
                    } else {
                        UiUpdateMsg::DirectoryLoaded(dir)
                    };
                    let _ = tx.try_send(msg);

                    // 各 ZIP のエントリ名リストをバックグラウンドで取得し、
                    // 完了後に FileEntriesUpdated を送信する。
                    // 親ディレクトリも含めて取得する（兄弟ディレクトリプリフェッチで
                    // 親ディレクトリ内の ZIP エントリ名を解決するために必要）。
                    match comic_loader
                        .get_file_entries(
                            paths,
                            file_entries_guard.clone(),
                            file_entries_semaphore.clone(),
                        )
                        .await
                    {
                        Ok(file_entries) => {
                            // 新しいファイル選択で打ち切った後は長さが一致しないため
                            // 結果を反映しない（次回のロードで再取得される）。
                            if !file_entries_guard.is_cancelled() {
                                let _ = tx.try_send(UiUpdateMsg::FileEntriesUpdated(
                                    path_clone_outer,
                                    Arc::new(file_entries),
                                ));
                            }
                        }
                        Err(e) => {
                            warn!("file_entries 取得エラー: {e}");
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                }
            }
        });
    }

    /// 親ディレクトリ内の兄弟ディレクトリ（現在のディレクトリ以外のサブディレクトリ）
    /// の内容をバックグラウンドで読み込みます。
    ///
    /// `self.directory` と `self.parent_directory` が両方設定されている場合、
    /// 親ディレクトリのファイルリストから現在のディレクトリの前後 ±10 エントリ以内の
    /// ディレクトリを特定し、それぞれの内容を非同期で読み込みます。
    /// 読み込み完了後に [`UiUpdateMsg::SiblingDirectoryLoaded`] を送信します。
    fn try_load_sibling_directories(&self) {
        const NEIGHBOR_PARENT: usize = 10;

        let Some(parent_dir) = &self.parent_directory else {
            return;
        };
        let Some(current_dir) = &self.directory else {
            return;
        };
        let Some(center_idx) = parent_dir.files.iter().position(|p| p == &current_dir.path)
        else {
            return;
        };

        let start = center_idx.saturating_sub(NEIGHBOR_PARENT);
        let end = (center_idx + NEIGHBOR_PARENT)
            .min(parent_dir.files.len().saturating_sub(1));

        for i in start..=end {
            let p = &parent_dir.files[i];
            // 現在のディレクトリ自体はスキップ
            if p == &current_dir.path {
                continue;
            }
            // 既に読み込み済みならスキップ
            if self.sibling_directories.contains_key(p) {
                continue;
            }

            let path = p.clone();
            let comic_loader = self.comic_loader.clone();
            let tx = self.update_tx.clone();
            let sort_type = self.sort_files.clone();
            let sort_order = self.sort_order.clone();

            // エントリ取得の中断判定ガードと同時実行制限セマフォ
            // （load_directory_content と同様の制御を兄弟ディレクトリにも適用）。
            let file_entries_guard = content::TaskGuard::new(
                self.background_generation.clone(),
                self.background_generation
                    .load(std::sync::atomic::Ordering::Acquire),
            );
            let file_entries_semaphore = self.file_entries_semaphore.clone();

            spawn_tracked(&self.tokio_rt, async move {
                // ディレクトリかどうか確認
                let metadata = match tokio::fs::metadata(&path).await {
                    Ok(m) => m,
                    Err(_) => return,
                };
                if !metadata.is_dir() {
                    return;
                }

                // ディレクトリ内容を読み込み
                match comic_loader
                    .list_directory_paths(&path, &sort_type, &sort_order)
                    .await
                {
                    Ok(paths) => {
                        let file_count = paths.len();
                        // 即座に SiblingDirectoryLoaded を送信（file_entries は空）
                        let dir = content::Directory {
                            path: path.clone(),
                            files: Arc::new(paths.clone()),
                            file_entries: Arc::new(vec![Vec::new(); file_count]),
                        };
                        let _ = tx.try_send(UiUpdateMsg::SiblingDirectoryLoaded(dir));

                        // 各 ZIP のエントリ名リストをバックグラウンド取得
                        match comic_loader
                            .get_file_entries(
                                paths,
                                file_entries_guard.clone(),
                                file_entries_semaphore.clone(),
                            )
                            .await
                        {
                            Ok(file_entries) => {
                                // 新しいファイル選択で打ち切った後は長さが一致しないため
                                // 結果を反映しない（次回のロードで再取得される）。
                                if !file_entries_guard.is_cancelled() {
                                    let _ = tx.try_send(UiUpdateMsg::FileEntriesUpdated(
                                        path,
                                        Arc::new(file_entries),
                                    ));
                                }
                            }
                            Err(e) => {
                                warn!("sibling file_entries 取得エラー: {e}");
                            }
                        }
                    }
                    Err(e) => {
                        warn!("sibling directory 読込エラー: {e}");
                    }
                }
            });
        }
    }

    /// 指定された ZIP パスのエントリ名リストを、全ディレクトリソースから検索して返します。
    ///
    /// 検索対象: `content_file`（現在開いている ZIP）→ `directory`（現在のディレクトリ）
    /// → `parent_directory`（親ディレクトリ）→ `sibling_directories`（兄弟ディレクトリ）。
    /// プリフェッチループで `CacheKey::ZipEntry` のエントリ名を正しく解決するために使用します。
    fn resolve_zip_entries(&self, zip_path: &std::path::Path) -> Option<Vec<String>> {
        // 1. 現在開いているファイル
        if let Some(file) = &self.content_file {
            if file.path.as_path() == zip_path {
                if let FileType::Zip(zip_file) = &file.file_type {
                    return Some(zip_file.entries.clone());
                }
            }
        }
        // 2. 現在のディレクトリ
        if let Some(dir) = &self.directory {
            if let Some(idx) = dir.files.iter().position(|p| p.as_path() == zip_path) {
                if let Some(entries) = dir.file_entries.get(idx) {
                    if !entries.is_empty() {
                        return Some(entries.clone());
                    }
                }
            }
        }
        // 3. 親ディレクトリ
        if let Some(dir) = &self.parent_directory {
            if let Some(idx) = dir.files.iter().position(|p| p.as_path() == zip_path) {
                if let Some(entries) = dir.file_entries.get(idx) {
                    if !entries.is_empty() {
                        return Some(entries.clone());
                    }
                }
            }
        }
        // 4. 兄弟ディレクトリ
        for sibling in self.sibling_directories.values() {
            if let Some(idx) = sibling.files.iter().position(|p| p.as_path() == zip_path) {
                if let Some(entries) = sibling.file_entries.get(idx) {
                    if !entries.is_empty() {
                        return Some(entries.clone());
                    }
                }
            }
        }
        None
    }

    /// 現在の `content_file` と `current_page_index` からキャッシュキーを計算します。
    ///
    /// [`FileType::Image`] の場合はファイルパス、[`FileType::Zip`] の場合は
    /// `(パス, ページインデックス)` をキーとします。それ以外は `None` を返します。
    fn current_cache_key(&self) -> Option<CacheKey> {
        let file = self.content_file.as_ref()?;
        match &file.file_type {
            FileType::Image(_) => Some(CacheKey::File(file.path.clone())),
            FileType::Zip(_) => {
                Some(CacheKey::ZipEntry(file.path.clone(), self.current_page_index))
            }
            _ => None,
        }
    }

    /// 現在の`content_file`と`current_page_index`に基づいて画像を表示します。
    fn load_image_for_display(&mut self) {
        let file = match self.content_file.as_ref() {
            Some(f) => f.clone(),
            None => return,
        };
        let page_index = self.current_page_index;

        let key = match &file.file_type {
            FileType::Image(_) => CacheKey::File(file.path.clone()),
            FileType::Zip(_) => CacheKey::ZipEntry(file.path.clone(), page_index),
            _ => return,
        };

        // UI スレッド（同期コンテキスト）から呼ばれるため try_lock を使用。
        // ロック取得失敗時は「キャッシュミス扱いでソースから読み込む」に倒し、表示遅延を防ぐ。
        let cached = self
            .image_cache
            .try_lock()
            .ok()
            .and_then(|mut cache| cache.get(&key));

        if let Some(image_data) = cached {
            debug!("Cache hit for {:?}", key);
            // `image_data` は `Arc<Vec<u8>>`。デコードは `&[u8]` で借用し、フルコピーは発生しない。
            self.decode_and_display(image_data.as_slice());
            // サムネイル生成タスクへは `Arc` をムーブ（参照カウント増加以外のコストなし）。
            // 最初の1ページ表示待ちの間はサムネイル生成をスキップし、
            // 選択ファイルの内容表示を最優先する。
            if self.pending_initial_display.is_none() {
                // サムネイル生成タスクへは `Arc` をムーブ（参照カウント増加以外のコストなし）。
                self.try_trigger_thumbnail(file, page_index, image_data);
            }
        } else {
            debug!("Cache miss for {:?}. Loading from source.", key);
            self.load_from_source_and_display(file, page_index, key.clone());
        }

        // 最初の1ページ表示を最優先するため、初回オープン時（pending_initial_display
        // がセットされている間）は隣接ページのプリフェッチをスキップする。
        // プリフェッチは ImageLoaded 受信時に遅延起動される。
        if self.pending_initial_display.is_none() {
            self.update_cache_and_prefetch(&key);
        }
    }

    /// サムネイル生成をバックグラウンドで試行します。
    ///
    /// `image_data` は `Arc<Vec<u8>>` を受け取り、spawn タスクへそのままムーブする。
    /// `&[u8]` ではなく `Arc` で受け渡すことで、UI スレッドでのフルコピーを回避する
    /// （spawn タスクは `'static` な所有権データを必要とするため）。
    ///
    /// 画像デコード + 縮小 + WebP エンコードは CPU 重処理のため、`spawn_blocking` で
    /// 実行し、ランタイムワーカースレッド（非同期タスクの駆動に使用）を占有しない
    /// ようにする。これにより表示・ナビゲーションに関わる非同期タスクの遅延を防ぐ。
    fn try_trigger_thumbnail(&self, file: ComicFile, page_index: usize, image_data: Arc<Vec<u8>>) {
        // ZIPの場合は最初のページのみ、画像の場合はその画像のみ
        let should_generate = match &file.file_type {
            FileType::Image(_) => true,
            FileType::Zip(_) => page_index == 0,
            _ => false,
        };

        if should_generate {
            let path = file.path.clone();
            let handle = self.tokio_rt.spawn_blocking(move || {
                // ensure_thumbnail が Vec<u8> を取る現仕様のため、ワーカースレッド側で Vec 化する
                // （UI スレッドではないため、ここでのフルコピーは許容される）。
                thumbnail::ThumbnailManager::ensure_thumbnail(path, image_data.as_slice().to_vec());
            });
            // panic 監視は spawn_tracked と同様に watch タスクで行う。
            self.tokio_rt.spawn(async move {
                if let Err(join_err) = handle.await {
                    tracing::error!("サムネイル生成タスクがパニックしました: {join_err}");
                }
            });
        }
    }

    /// 現在開いているファイルの位置にサムネイル生成のフォーカスを設定します。
    ///
    /// [`thumbnail::ThumbnailWorker::new_list`] はフォーカスをリスト先頭（0）にリセットする
    /// ため、ディレクトリ一覧の再取得完了後（[`UiUpdateMsg::DirectoryLoaded`] 受信時）にも
    /// 呼び出すことで、サムネイル生成順をユーザーの現在位置中心に保つ。
    /// 現在位置周辺から生成することで、ナビゲーション先のファイル読込と遠いファイルの
    /// サムネイル生成が競合しにくくなる。
    fn update_thumbnail_focus(&self) {
        if let Some(file) = &self.content_file {
            if let Some(dir) = &self.directory {
                if let Some(idx) = dir.files.iter().position(|p| p == &file.path) {
                    debug!("Setting thumbnail focus to index {} ({:?})", idx, file.path);
                    self.thumbnail_worker.set_focus(idx);
                }
            }
        }
    }

    /// ソースから画像を直接読み込み、表示し、キャッシュに格納する
    fn load_from_source_and_display(&self, file: ComicFile, page_index: usize, key: CacheKey) {
        let comic_loader = self.comic_loader.clone();
        let tx = self.update_tx.clone();
        let image_cache = self.image_cache.clone();
        // 最初の1ページ表示待ち（D&D/ファイル選択直後）かどうか。
        // 待ちの間はサムネイル生成をスキップし、選択ファイルの表示を最優先する
        // （サムネイルは ThumbnailWorker が new_list 処理で後から生成するため、
        // 結果的に二重生成の回避にもなる）。
        let defer_thumbnail = self.pending_initial_display.is_some();

        spawn_tracked(&self.tokio_rt, async move {
            // 処理時間計測の開始。読込内容（ファイルパス・ページ・エントリ名）をログ出力する。
            let read_start = std::time::Instant::now();
            match &file.file_type {
                FileType::Image(_) => debug!("画像読込開始: {:?}", file.path),
                FileType::Zip(zip_file) => {
                    if let Some(entry) = zip_file.entries.get(page_index) {
                        debug!(
                            "ZIP エントリ読込開始: {:?}[{}] = {}",
                            file.path, page_index, entry
                        );
                    }
                }
                _ => {}
            }

            let image_data_result = match &file.file_type {
                FileType::Image(_) => tokio::fs::read(&file.path).await.map_err(|e| e.into()),
                FileType::Zip(zip_file) => match zip_file.entries.get(page_index) {
                    Some(entry) => comic_loader
                        .load_image_from_zip(&zip_file.path, entry)
                        .await
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string())),
                    None => Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "Page not found in zip",
                    )),
                },
                // FileType は Image/Zip 以外は上位（load_image_for_display 等）で return 済みだが、
                // 静的保証ではないため、安全側に倒して警告ログ付きで early return する。
                _ => {
                    tracing::warn!("未対応の FileType です: {:?}", file.file_type);
                    return;
                }
            };

            match image_data_result {
                Ok(data) => {
                    debug!(
                        "読込完了: {} バイト ({} KiB)、所要時間 {:?}",
                        data.len(),
                        data.len() / 1024,
                        read_start.elapsed()
                    );
                    // Vec<u8> を Arc で包み、キャッシュ挿入とデコード/サムネイルで共有（フルコピー回避）。
                    let data = Arc::new(data);
                    // 表示用の読み込みは insert（evict あり）で確実にキャッシュへ格納する。
                    // プリフェッチ（insert_prefetched_data）と異なり、LRU 古い順に evict
                    // してでも現在表示中の画像をキャッシュに残す。
                    image_cache.lock().await.insert(key, data.clone());
                    // キャッシュ挿入後のメモリ使用量をログ出力。
                    {
                        let cache = image_cache.lock().await;
                        let usage = cache.current_memory_usage();
                        debug!(
                            "キャッシュ使用量: {} バイト ({} MiB)",
                            usage,
                            usage / 1024 / 1024
                        );
                    }
                    let decode_start = std::time::Instant::now();
                    if let Some(color_image) = content::decode_bytes_to_color_image(&data) {
                        debug!("デコード完了: 所要時間 {:?}", decode_start.elapsed());
                        let _ = tx.try_send(UiUpdateMsg::ImageLoaded(color_image));

                        // サムネイル生成をこのタスク内からでも別タスクとしてキック。
                        // ただし最初の1ページ表示待ちの間（defer_thumbnail = true）は
                        // スキップし、選択ファイルの内容表示を最優先する。
                        let should_generate = !defer_thumbnail
                            && match &file.file_type {
                                FileType::Image(_) => true,
                                FileType::Zip(_) => page_index == 0,
                                _ => false,
                            };
                        if should_generate {
                            let path = file.path.clone();
                            // Arc の clone（参照カウントのみ）で共有し、ワーカー側で Vec 化する。
                            let data_for_thumb = data.clone();
                            // 画像デコード + 縮小 + WebP エンコードは CPU 重処理のため、
                            // ランタイムワーカーを占有しないよう spawn_blocking で実行する。
                            let handle = tokio::task::spawn_blocking(move || {
                                thumbnail::ThumbnailManager::ensure_thumbnail(
                                    path,
                                    data_for_thumb.as_slice().to_vec(),
                                );
                            });
                            tokio::spawn(async move {
                                if let Err(join_err) = handle.await {
                                    tracing::error!(
                                        "サムネイル生成タスクがパニックしました: {join_err}"
                                    );
                                }
                            });
                        }
                    } else {
                        let _ =
                            tx.try_send(UiUpdateMsg::Error("Failed to decode image".to_string()));
                    }
                }
                Err(e) => {
                    let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                }
            }
        });
    }

    /// バイトデータから画像をデコードしてUIに表示する
    ///
    /// `&[u8]` を受け取り、データのフルコピーなしでデコードする。
    fn decode_and_display(&self, image_data: &[u8]) {
        // UI スレッドから呼ばれるため try_send を使用（.await 不可）。
        let decode_start = std::time::Instant::now();
        debug!(
            "キャッシュヒット画像のデコード開始: {} バイト ({} KiB)",
            image_data.len(),
            image_data.len() / 1024
        );
        if let Some(color_image) = content::decode_bytes_to_color_image(image_data) {
            debug!(
                "デコード完了（キャッシュヒット）: 所要時間 {:?}",
                decode_start.elapsed()
            );
            let _ = self
                .update_tx
                .try_send(UiUpdateMsg::ImageLoaded(color_image));
        } else {
            let _ = self.update_tx.try_send(UiUpdateMsg::Error(
                "Failed to decode cached image".to_string(),
            ));
        }
    }

    /// プリフェッチ対象キーを計算し、必要なプリフェッチタスクを開始する
    fn update_cache_and_prefetch(&mut self, center_key: &CacheKey) {
        // 親ディレクトリ内の隣接エントリ数上限（前後それぞれ）。
        // 現在のディレクトリの前後のファイル・ディレクトリを対象とする。
        const NEIGHBOR_PARENT: usize = 10;

        let Some(all_keys) = (|| -> Option<Vec<CacheKey>> {
            let file = self.content_file.as_ref()?;

            // 親ディレクトリがあり、現在のディレクトリがそのリストに含まれている場合、
            // 親ディレクトリのファイルリストを基準に all_keys を構築する。
            // これにより兄弟ディレクトリや親ディレクトリ内の ZIP・画像も
            // プリフェッチ対象に含まれる（ディレクトリ境界をまたぐ）。
            if let Some(parent_dir) = self.parent_directory.as_ref() {
                if let Some(current_dir) = self.directory.as_ref() {
                    if let Some(center_idx) =
                        parent_dir.files.iter().position(|p| p == &current_dir.path)
                    {
                        let start = center_idx.saturating_sub(NEIGHBOR_PARENT);
                        let end = (center_idx + NEIGHBOR_PARENT)
                            .min(parent_dir.files.len().saturating_sub(1));

                        let mut keys = Vec::new();
                        for i in start..=end {
                            let p = &parent_dir.files[i];
                            let ext = p
                                .extension()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .to_lowercase();

                            if p == &current_dir.path {
                                // 現在のディレクトリ: 内部のファイルを展開
                                expand_directory_to_keys(current_dir, file, &mut keys);
                            } else if ext == "zip" {
                                // 親ディレクトリ内の ZIP: エントリ名リストから展開
                                let entries =
                                    parent_dir.file_entries.get(i).cloned().unwrap_or_default();
                                for page_idx in 0..entries.len() {
                                    keys.push(CacheKey::ZipEntry(p.clone(), page_idx));
                                }
                            } else if ImageExtension::from_str(&ext).is_some() {
                                // 親ディレクトリ内の画像
                                keys.push(CacheKey::File(p.clone()));
                            } else {
                                // 兄弟ディレクトリ: 読み込み済みなら展開
                                if let Some(sibling) = self.sibling_directories.get(p) {
                                    expand_directory_to_keys(sibling, file, &mut keys);
                                }
                            }
                        }
                        return Some(keys);
                    }
                }
            }

            // フォールバック1: 親ディレクトリがない場合、現在のディレクトリのみで構築。
            if let Some(dir) = self.directory.as_ref() {
                if dir.files.iter().any(|p| p == &file.path) {
                    let mut keys = Vec::new();
                    expand_directory_to_keys(dir, file, &mut keys);
                    return Some(keys);
                }
            }

            // フォールバック2: ディレクトリがない、またはファイルがリストにない場合。
            // 現在のファイル内のみの all_keys を構築する。
            match &file.file_type {
                FileType::Image(_) => None,
                FileType::Zip(zip_file) => Some(
                    (0..zip_file.entries.len())
                        .map(|i| CacheKey::ZipEntry(file.path.clone(), i))
                        .collect(),
                ),
                _ => None,
            }
        })() else {
            return;
        };

        // all_keys を protected set に変換（現在位置の±10ファイル範囲内のキー）。
        // 「現在位置から±10ファイル以内にない画像は evict する」要件に対応。
        let protected: std::collections::HashSet<CacheKey> = all_keys.iter().cloned().collect();

        // UI スレッドから呼ばれるため try_lock を使用。
        // ロック取得失敗時はそのフレームのプリフェッチをスキップする。
        let keys_to_prefetch = match self.image_cache.try_lock() {
            Ok(mut cache) => {
                // 範囲外エントリを evict（protected set に含まれないキーを削除）
                cache.evict_outside_keys(&protected);
                // プリフェッチ対象キーを計算
                cache.compute_prefetch_keys(center_key, &all_keys)
            }
            Err(e) => {
                debug!(
                    "image_cache の try_lock に失敗したためプリフェッチキー計算をスキップします: {}",
                    e
                );
                return;
            }
        };

        // プリフェッチで開くファイル数を10ファイルに制限する。
        // compute_prefetch_keys は中心に近い順（読書順）にキーを返すため、
        // 最初の10ファイル分のキーのみを保持することで、近いファイルを優先する。
        // 「読み込むファイル数は10が限界」という要件に対応。
        const MAX_PREFETCH_FILES: usize = 10;
        let mut seen_files: Vec<PathBuf> = Vec::new();
        let keys_to_prefetch: Vec<CacheKey> = keys_to_prefetch
            .into_iter()
            .filter(|key| {
                let path: &PathBuf = match key {
                    CacheKey::File(p) => p,
                    CacheKey::ZipEntry(p, _) => p,
                };
                if seen_files.iter().any(|p| p == path) {
                    true
                } else if seen_files.len() < MAX_PREFETCH_FILES {
                    seen_files.push(path.clone());
                    true
                } else {
                    false
                }
            })
            .collect();

        if !keys_to_prefetch.is_empty() {
            debug!(
                "Prefetching {} keys from {} files.",
                keys_to_prefetch.len(),
                seen_files.len()
            );

            for key in keys_to_prefetch {
                // CacheKey::ZipEntry の index から該当エントリ名を解決する。
                // resolve_zip_entries が全ディレクトリソース（現在のファイル・
                // 現在のディレクトリ・親ディレクトリ・兄弟ディレクトリ）から
                // zip_path に対応するエントリ名リストを検索する。
                let zip_entry_name = match &key {
                    CacheKey::ZipEntry(zip_path, index) => {
                        self.resolve_zip_entries(zip_path.as_path())
                            .and_then(|entries| entries.get(*index).cloned())
                    }
                    _ => None,
                };

                let comic_loader = self.comic_loader.clone();
                let image_cache = self.image_cache.clone();
                // プリフェッチの中断判定ガードと同時実行制限セマフォ。
                // セマフォ取得を待っている間に新しいファイルが選択された場合は
                // 実行を開始せず中断する（選択ファイルの読込をまっさかに行うため）。
                let guard = content::TaskGuard::new(
                    self.background_generation.clone(),
                    self.background_generation
                        .load(std::sync::atomic::Ordering::Acquire),
                );
                let semaphore = self.prefetch_semaphore.clone();
                spawn_tracked(&self.tokio_rt, async move {
                    // 同時実行数を制限して、選択ファイル読込用の blocking スレッドを確保する。
                    let Ok(_permit) = semaphore.acquire_owned().await else {
                        return;
                    };
                    // 待機後・実行前に世代チェック（新しいファイル選択なら中断）。
                    if guard.is_cancelled() {
                        return;
                    }
                    let data_result = match &key {
                        CacheKey::File(path) => {
                            debug!("プリフェッチ読込開始（単独画像）: {:?}", path);
                            tokio::fs::read(path).await.map_err(|e| e.to_string())
                        }
                        CacheKey::ZipEntry(zip_path, _) => {
                            // エントリ名が解決できない場合はスキップする
                            // （file_entries 未取得の ZIP など）。
                            let Some(entry_name) = zip_entry_name.as_ref() else {
                                return;
                            };
                            debug!("Prefetching ZIP entry: {:?}[{}]", zip_path, entry_name);
                            comic_loader
                                .load_image_from_zip(zip_path, entry_name)
                                .await
                                .map_err(|e| e.to_string())
                        }
                    };
                    if let Ok(data) = data_result {
                        // Vec<u8> を Arc で包んでキャッシュへ共有挿入（フルコピー回避）。
                        // 非同期タスク内のため lock().await で取得。
                        image_cache
                            .lock()
                            .await
                            .insert_prefetched_data(key, Arc::new(data));
                    }
                });
            }
        }
    }

    /// フィルタリングされたファイルリストを取得します。
    fn get_filtered_files(&self) -> Vec<PathBuf> {
        let Some(dir) = &self.directory else {
            return Vec::new();
        };
        if self.file_filter.is_empty() {
            return (*dir.files).clone();
        }
        let filter = self.file_filter.to_lowercase();
        dir.files
            .iter()
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().to_lowercase().contains(&filter))
                    .unwrap_or(false)
            })
            .cloned()
            .collect()
    }

    /// 次のコンテンツ（画像/ページ/コンテナ）を表示します。
    pub fn show_next_content(&mut self) {
        let file = match self.content_file.as_ref() {
            Some(f) => f,
            _ => return,
        };

        if let FileType::Zip(zip_file) = &file.file_type {
            if self.current_page_index + 1 < zip_file.entries.len() {
                self.current_page_index += 1;
                debug!("Next page in zip: {}", self.current_page_index);
                self.load_image_for_display();
                return;
            }
        }

        // 2. 現在のファイルが属するディレクトリ内の次のファイルに移動します。
        //    フィルタリングが有効な場合は、フィルタリングされたリスト内を移動します。
        let files = self.get_filtered_files();
        if let Some(current_idx) = files.iter().position(|p| p == &file.path) {
            if let Some(next_path) = files.get(current_idx + 1) {
                self.load_and_open_path(next_path.clone(), InitialPage::First);
                return;
            }
        }
        // 3. 現在のディレクトリの次のコンテナ（親ディレクトリ内の次のディレクトリまたはZIPファイル）に移動します。
        //    - 上記の条件が満たされない場合、`move_to_container(true)` を呼び出して次のコンテナに移動します。
        self.move_to_container(true);
    }

    /// 前のコンテンツ（画像/ページ/コンテナ）を表示します。
    ///
    /// この関数は、現在の表示状態に基づいて、前の画像、ZIPファイル内の前のページ、
    /// または親ディレクトリ内の前のコンテナ（ディレクトリ/ZIPファイル）に移動します。
    ///
    /// # 動作
    /// 1. `self.content_file` と `self.directory` が存在しない場合は処理を終了します。
    /// 2. 現在のファイルがZIPファイルの場合、前のページに移動します。
    ///    - `self.current_page_index` が0より大きい場合、インデックスをデクリメントし、
    ///      `load_image_for_display` を呼び出して新しいページを表示します。
    /// 3. 現在のファイルが属するディレクトリ内の前のファイルに移動します。
    ///    - `dir.files.iter().position(|p| p == &file.path)` で現在のファイルのインデックスを取得します。
    ///    - 前のファイルが存在する場合 (`current_idx > 0` かつ `dir.files.get(current_idx - 1)`)、
    ///      そのパスを `load_and_open_path` に渡し、最後のページから開きます。
    /// 4. 現在のディレクトリの前のコンテナ（親ディレクトリ内の前のディレクトリまたはZIPファイル）に移動します。
    ///    - 上記の条件が満たされない場合、`move_to_container(false)` を呼び出して前のコンテナに移動します。
    pub fn show_previous_content(&mut self) {
        let file = match self.content_file.as_ref() {
            Some(f) => f,
            _ => return,
        };

        if let FileType::Zip(_) = &file.file_type {
            if self.current_page_index > 0 {
                self.current_page_index -= 1;
                debug!("Previous page in zip: {}", self.current_page_index);
                self.load_image_for_display();
                return;
            }
        }

        let files = self.get_filtered_files();
        if let Some(current_idx) = files.iter().position(|p| p == &file.path) {
            if current_idx > 0 {
                if let Some(prev_path) = files.get(current_idx - 1) {
                    self.load_and_open_path(prev_path.clone(), InitialPage::Last);
                    return;
                }
            }
        }
        self.move_to_container(false);
    }

    /// 次または前のコンテナ（ディレクトリ/ZIP）に移動します。
    ///
    /// この関数は、現在のディレクトリが属する親ディレクトリ内のファイルリストを検索し、
    /// 指定された方向（次または前）に応じて、次のまたは前のコンテナファイルを開きます。
    ///
    /// # 引数
    /// - `next`: `true` の場合、次のコンテナに移動します。`false` の場合、前のコンテナに移動します。
    ///
    /// # 動作
    /// 1. `self.parent_directory` と `self.current_directory_path` が存在しない場合は処理を終了します。
    /// 2. `parent_dir.files` 内で `current_dir_path` のインデックスを検索します。
    /// 3. インデックスが見つかった場合：
    ///    - `next` の値に基づいて、ターゲットとなるインデックス (`target_idx`) を計算します。
    ///      - `next` が `true`: `current_idx + 1`
    ///      - `next` が `false`: `current_idx.saturating_sub(1)` (アンダーフロー防止)
    ///    - `parent_dir.files.get(target_idx)` でターゲットパスを取得します。
    ///    - ターゲットパスが存在する場合、`load_and_open_path` を呼び出してそのコンテナを開きます。
    ///      - `next` が `true` の場合、`InitialPage::First` から開きます。
    ///      - `next` が `false` の場合、`InitialPage::Last` から開きます。
    fn move_to_container(&mut self, next: bool) {
        debug!(
            "Moving to {} container,{}",
            if next { "next" } else { "previous" },
            self.current_directory_path
                .as_ref()
                .map(|p| format!(" current dir: {:?}", p))
                .unwrap_or_default()
        );
        let (parent_dir, current_dir_path) = match (
            self.parent_directory.as_ref(),
            self.current_directory_path.as_ref(),
        ) {
            (Some(pd), Some(cdp)) => (pd, cdp),
            _ => {
                return;
            }
        };

        if let Some(current_idx) = parent_dir.files.iter().position(|p| p == current_dir_path) {
            let target_idx = if next {
                current_idx + 1
            } else {
                current_idx.saturating_sub(1)
            };
            if let Some(target_path) = parent_dir.files.get(target_idx) {
                let initial_page = if next {
                    InitialPage::First
                } else {
                    InitialPage::Last
                };
                self.load_and_open_path(target_path.clone(), initial_page);
            }
        }
    }
}

/// ディレクトリ内のファイルを [`CacheKey`] のリストに展開する。
///
/// 現在のディレクトリ（`current_file` が含まれる）の場合は、前後の ZIP・画像数に
/// 制限を設ける（`NEIGHBOR_ZIPS` / `NEIGHBOR_IMAGES`）。
/// 兄弟ディレクトリ（`current_file` が含まれない）の場合は全ファイルを展開する
/// （`compute_prefetch_keys` のウィンドウ機能で前後1000ページに絞り込まれる）。
fn expand_directory_to_keys(
    dir: &content::Directory,
    current_file: &content::ComicFile,
    keys: &mut Vec<CacheKey>,
) {
    const NEIGHBOR_ZIPS: usize = 10;
    const NEIGHBOR_IMAGES: usize = 1000;

    let center_file_idx = dir.files.iter().position(|p| p == &current_file.path);
    let is_current_dir = center_file_idx.is_some();

    for (i, p) in dir.files.iter().enumerate() {
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        if ext == "zip" {
            // 現在のディレクトリの場合は隣接 ZIP 数を制限
            if is_current_dir {
                let distance = i.abs_diff(center_file_idx.unwrap());
                if distance > NEIGHBOR_ZIPS {
                    continue;
                }
            }
            let entries: Vec<String> = if p == &current_file.path {
                match &current_file.file_type {
                    FileType::Zip(zip_file) => zip_file.entries.clone(),
                    _ => continue,
                }
            } else {
                dir.file_entries.get(i).cloned().unwrap_or_default()
            };
            for page_idx in 0..entries.len() {
                keys.push(CacheKey::ZipEntry(p.clone(), page_idx));
            }
        } else if ImageExtension::from_str(&ext).is_some() {
            // 現在のディレクトリの場合は隣接画像数を制限
            if is_current_dir {
                let distance = i.abs_diff(center_file_idx.unwrap());
                if distance > NEIGHBOR_IMAGES {
                    continue;
                }
            }
            keys.push(CacheKey::File(p.clone()));
        }
    }
}

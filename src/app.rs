//! アプリケーションの状態管理と UI 更新の中核。
//!
//! [`MyApp`] の状態定義・初期化と、責務ごとに分割したサブモジュールで構成される:
//! - `messages` — UI 更新メッセージ（[`UiUpdateMsg`]）の処理
//! - `commands` — UI コマンド・D&D・ナビゲーション入力の処理
//! - `loader` — ファイル/ディレクトリの読み込み
//! - `display` — 画像の表示（キャッシュ・デコード・サムネイル）
//! - `prefetch` — 隣接ページのプリフェッチ
//! - `navigation` — 前/次コンテンツへの移動

mod commands;
mod display;
mod loader;
mod messages;
pub(crate) mod metadata;
mod navigation;
mod prefetch;

use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::{path::PathBuf, sync::Arc};
use tokio::runtime;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::content;

use crate::settings;
use crate::thumbnail;
use crate::view;

/// アプリケーションのメイン状態を保持する構造体です。
///
/// フィールドは非公開だが、このモジュールの子孫（`commands` / `loader` 等）からは
/// 直接アクセスできる（Rust のプライバシールール: 非公開アイテムは定義モジュールと
/// その子孫からアクセス可能）。
pub(crate) struct MyApp {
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
    /// メタデータ抽出器(Lua ルールチェーン)。
    metadata_extractor: Arc<crate::metadata::extractor::MetadataExtractor>,
    /// メタデータの永続ストア。開けなかった場合は `None`(永続化のみ省略し機能は継続)。
    metadata_store: Option<Arc<crate::metadata::store::MetadataStore>>,
    /// メモリ上のメタデータインデックス(UI スレッドからの参照用)。
    metadata_index: crate::metadata::store::StoreIndex,
    /// 読み込んだルールセット全体の digest(スキャン記録の無効化判定用)。
    rules_digest: String,
    /// メタデータ抽出のグローバル同時実行数上限を制御するセマフォ。
    metadata_semaphore: Arc<tokio::sync::Semaphore>,
    /// タグクエリの選択モード(GUI)。
    query_mode: crate::metadata::query::QueryMode,
    /// GUI で選択中のタグキー(選択順)。
    selected_tags: Vec<String>,
    /// タグ一覧の絞り込みテキスト(大文字小文字を区別しない部分一致、空白区切りは AND)。
    tag_filter: String,
    /// SQL ライク記述の入力テキスト(GUI 操作時に自動同期される)。
    query_text: String,
    /// SQL ライク記述のパースエラー(直前の適用試行)。
    query_error: Option<String>,
    /// 適用中のクエリ式(未設定なら全件表示)。
    query_expr: Option<crate::metadata::query::QueryExpr>,
    /// クエリの評価結果(表示対象パス集合)。クエリ・メタデータ変更時に再計算する。
    query_result: HashSet<PathBuf>,
    /// 現在のディレクトリ内のタグ一覧(頻度降順)キャッシュ。
    tag_summary: Vec<crate::metadata::store::TagSummary>,
    /// タグ一覧の再集計が必要かどうか。
    tag_summary_dirty: bool,
}

/// エントリ取得（`get_file_entries`）のグローバル同時実行数上限。
const FILE_ENTRIES_CONCURRENCY: usize = 4;
/// プリフェッチ読込のグローバル同時実行数上限。
const PREFETCH_CONCURRENCY: usize = 4;
/// メタデータ抽出のグローバル同時実行数上限。
const METADATA_CONCURRENCY: usize = 2;

// UI構築のために必要なアプリケーション状態をまとめた構造体
pub(crate) struct ComicViewerAppState<'a> {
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
    /// 現在のディレクトリ内のタグ一覧(頻度降順)。
    pub tag_summary: &'a [crate::metadata::store::TagSummary],
    /// 表示中ファイルのメタデータ。
    pub current_metadata: Option<Arc<crate::metadata::MetadataDocument>>,
    /// GUI で選択中のタグキー。
    pub selected_tags: &'a [String],
    /// タグ一覧の絞り込みテキスト。
    pub tag_filter: &'a mut String,
    /// ファイル一覧ペインが展開されているかどうか。
    pub file_list_pane_expanded: bool,
    /// タグペインが展開されているかどうか。
    pub tag_pane_expanded: bool,
    /// タグクエリの選択モード。
    pub query_mode: &'a crate::metadata::query::QueryMode,
    /// SQL ライク記述の入力テキスト。
    pub query_text: &'a mut String,
    /// SQL ライク記述のパースエラー。
    pub query_error: &'a Option<String>,
    /// クエリの評価結果(表示対象パス集合)。クエリ未設定なら `None`。
    pub query_result: Option<&'a HashSet<PathBuf>>,
}

/// UIの更新メッセージを定義します。
pub(crate) enum UiUpdateMsg {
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
    /// メタデータのスキャンが完了した(単一・一括ともにこちらで通知)。
    MetadataUpdated {
        /// 抽出できたドキュメント。
        docs: Vec<Arc<crate::metadata::MetadataDocument>>,
        /// スキャン済みコンテナとその fingerprint(メタデータ無しのコンテナを含む)。
        scanned: Vec<(PathBuf, String)>,
    },
    Error(String),
}

/// 読み込み後の初期ページ指定
#[derive(Clone, Copy)]
pub(crate) enum InitialPage {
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
        // タグ一覧はメタデータ・ディレクトリ変更時のみ再集計する(毎フレームの計算を避ける)。
        self.refresh_tag_summary();
        let current_metadata = self.current_metadata();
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
            tag_summary: &self.tag_summary,
            current_metadata,
            selected_tags: &self.selected_tags,
            tag_filter: &mut self.tag_filter,
            file_list_pane_expanded: self.app_settings.file_list_pane_expanded,
            tag_pane_expanded: self.app_settings.tag_pane_expanded,
            query_mode: &self.query_mode,
            query_text: &mut self.query_text,
            query_error: &self.query_error,
            query_result: self.query_expr.as_ref().map(|_| &self.query_result),
        };

        let commands = self.ui_state.build_ui(ui, frame, &mut app_state);
        for command in commands {
            self.handle_ui_command(command);
        }

        self.ui_file_drag_and_drop(&ctx);
        self.handle_image_navigation(&ctx);
        self.handle_update_messages(&ctx);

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
    /// 現在の状態（ソート順・キャッシュ上限・最後に開いたディレクトリ）を
    /// 設定へ反映してファイルに永続化します。
    pub(super) fn update_and_save_settings(&mut self) {
        self.app_settings.sort_files = self.sort_files.clone();
        self.app_settings.sort_order = self.sort_order.clone();
        self.app_settings.max_load_use_memory = self.max_load_use_memory;
        self.app_settings.last_open_dir = self.ui_state.last_open_dir.clone();
        self.app_settings.save();
    }

    pub(crate) fn new(cc: &eframe::CreationContext<'_>) -> Self {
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

        // メタデータ解析: ルールは設定ディレクトリ(初回は既定ルールをシード)、
        // 実行ファイル配置場所、カレントディレクトリの各 rules/ から読み込む。
        // ストアを開けない場合は永続化を省略してメモリ上のみで機能を継続する。
        let metadata_rules = {
            let mut dirs: Vec<PathBuf> = Vec::new();
            if let Some(config_dir) = settings::AppSettings::get_config_dir() {
                dirs.push(config_dir.join("rules"));
            }
            if let Ok(exe_path) = std::env::current_exe() {
                if let Some(exe_dir) = exe_path.parent() {
                    dirs.push(exe_dir.join("rules"));
                }
            }
            dirs.push(PathBuf::from("rules"));
            let set = crate::metadata::lua_rules::LuaRuleSet::load_from_dirs(&dirs);
            let names: Vec<&str> = set.rules.iter().map(|r| r.name.as_str()).collect();
            debug!("読み込んだメタデータルール: {names:?}");
            Arc::new(set)
        };
        let rules_digest = metadata_rules.digest();
        let metadata_extractor = Arc::new(crate::metadata::extractor::MetadataExtractor::new(
            Arc::clone(&metadata_rules),
        ));
        let (metadata_store, metadata_index) = match settings::AppSettings::get_cache_dir() {
            Some(cache_dir) if std::fs::create_dir_all(&cache_dir).is_ok() => {
                match crate::metadata::store::MetadataStore::open(cache_dir.join("metadata.redb")) {
                    Ok(store) => match store.load_all() {
                        Ok(mut index) => {
                            // ルールの追加・変更・削除を反映し、古くなったドキュメントと
                            // スキャン記録を無効化する(次回の参照時に再解析される)。
                            let changes = index.invalidate_stale(&metadata_rules);
                            if !changes.removed_documents.is_empty() {
                                debug!(
                                    "ルール変更を反映してドキュメントを無効化しました: {} 件",
                                    changes.removed_documents.len()
                                );
                                for path in &changes.removed_documents {
                                    if let Err(e) = store.remove(&path.to_string_lossy()) {
                                        warn!("古いドキュメントの削除に失敗しました: {e}");
                                    }
                                }
                            }
                            if changes.scanned_cleared {
                                debug!("ルールセットが変わったためスキャン記録を無効化しました");
                                if let Err(e) = store.clear_scanned() {
                                    warn!("スキャン記録の削除に失敗しました: {e}");
                                }
                            }
                            debug!("メタデータストアをロードしました: {} 件", index.len());
                            (Some(Arc::new(store)), index)
                        }
                        Err(e) => {
                            warn!("メタデータストアの読み込みに失敗しました: {e}");
                            (None, Default::default())
                        }
                    },
                    Err(e) => {
                        warn!("メタデータストアを開けませんでした: {e}");
                        (None, Default::default())
                    }
                }
            }
            _ => (None, Default::default()),
        };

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
            metadata_extractor,
            metadata_store,
            metadata_index,
            rules_digest,
            metadata_semaphore: Arc::new(tokio::sync::Semaphore::new(METADATA_CONCURRENCY)),
            query_mode: crate::metadata::query::QueryMode::And,
            selected_tags: Vec::new(),
            tag_filter: String::new(),
            query_text: String::new(),
            query_error: None,
            query_expr: None,
            query_result: HashSet::new(),
            tag_summary: Vec::new(),
            tag_summary_dirty: true,
        }
    }
}

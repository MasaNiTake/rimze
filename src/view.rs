use crate::app::metadata::file_matches_filters;
use crate::app::ComicViewerAppState;
use crate::content::{FileType, SortOrder, SortType};
use crate::metadata::query::QueryMode;
use crate::thumbnail::ThumbnailManager;
use eframe::egui::{self};
use std::path::PathBuf;

/// UIからアプリケーションのメインロジックへ送られるコマンドを定義します。
pub enum UiCommand {
    OpenFile(PathBuf),
    OpenFileDialog,
    CloseFile,
    SetSortAndOrder(SortType, SortOrder),
    ChangePage(usize),
    SetMaxMemory(usize),
    SetLanguage(crate::settings::Language),
    /// タグの選択をトグルする(引数は正規化タグキー)。
    ToggleTag(String),
    /// タグを選択に追加する(選択済みなら何もしない)。
    SelectTag(String),
    /// タグクエリの選択モード(AND / OR)を切り替える。
    SetQueryMode(QueryMode),
    /// SQL ライク記述のテキストをパースしてクエリへ適用する。
    ApplyQueryText,
    /// タグクエリをすべて解除する。
    ClearQuery,
    /// 左右の列(ペイン)を展開・折りたたみする。
    SetPaneExpanded(Pane, bool),
}

/// 開閉できる縦の列(ペイン)の識別子。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    /// ファイル一覧の列。
    FileList,
    /// タグの列。
    Tags,
}

impl Pane {
    /// 折りたたみ済みのときに表示する細いストリップのパネル ID。
    fn collapsed_panel_id(self) -> &'static str {
        match self {
            Pane::FileList => "side_panel_collapsed",
            Pane::Tags => "tags_panel_collapsed",
        }
    }
}

/// 折りたたみ済みストリップの幅(ピクセル)。
const COLLAPSED_PANE_WIDTH: f32 = 22.0;

pub struct ComicViewerUI {
    pub last_open_dir: Option<PathBuf>,
    pub last_selected_path: Option<PathBuf>,
}

impl ComicViewerUI {
    /// 新しい`ComicViewerUI`インスタンスを作成します。
    pub fn new(last_open_dir: Option<PathBuf>) -> Self {
        Self {
            last_open_dir,
            last_selected_path: None,
        }
    }

    fn tr<'a>(&self, lang: &crate::settings::Language, ja: &'a str, en: &'a str) -> &'a str {
        match lang {
            crate::settings::Language::Japanese => ja,
            crate::settings::Language::English => en,
        }
    }

    /// アプリケーションのメインUIを構築します。
    pub fn build_ui(
        &mut self,
        ui: &mut egui::Ui,
        _frame: &mut eframe::Frame,
        app_state: &mut ComicViewerAppState,
    ) -> Vec<UiCommand> {
        let mut commands = Vec::new();
        let ctx = ui.ctx();

        let monitor_height =
            ctx.input(|i| i.viewport().monitor_size.map(|s| s.y).unwrap_or(1080.0));
        let thumb_height = monitor_height * 0.05;

        commands.extend(self.top_panel(ui, app_state));
        commands.extend(self.side_panel(ui, app_state, thumb_height));
        // タグの選択・絞り込みはファイル一覧とは別の列に分離する。
        // 各列はヘッダーの « ボタンで細いストリップに折りたたみ、» で再展開できる。
        commands.extend(self.tags_panel(ui, app_state));
        commands.extend(self.bottom_panel(ui, app_state));
        self.central_panel(ui, app_state);

        commands
    }

    /// アプリケーションの上部パネル（メニューバー）を構築します。
    fn top_panel(
        &mut self,
        ui: &mut egui::Ui,
        app_state: &mut ComicViewerAppState,
    ) -> Vec<UiCommand> {
        let mut commands = Vec::new();
        eframe::egui::Panel::top("top_panel").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button(self.tr(app_state.language, "ファイル", "File"), |ui| {
                    if ui
                        .button(self.tr(app_state.language, "開く", "Open"))
                        .clicked()
                    {
                        commands.push(UiCommand::OpenFileDialog);
                        ui.close();
                    }
                    if ui
                        .button(self.tr(app_state.language, "閉じる", "Close"))
                        .clicked()
                    {
                        commands.push(UiCommand::CloseFile);
                        ui.close();
                    }
                });
                ui.menu_button(self.tr(app_state.language, "設定", "Settings"), |ui| {
                    ui.menu_button(
                        self.tr(app_state.language, "ソート順", "Sort Order"),
                        |ui| {
                            ui.menu_button(
                                self.tr(app_state.language, "ファイル名", "File Name"),
                                |ui| {
                                    let is_asc = app_state.sort_files == &SortType::FileName
                                        && app_state.sort_order == &SortOrder::Ascending;
                                    if ui
                                        .radio(
                                            is_asc,
                                            self.tr(app_state.language, "昇順", "Ascending"),
                                        )
                                        .clicked()
                                    {
                                        commands.push(UiCommand::SetSortAndOrder(
                                            SortType::FileName,
                                            SortOrder::Ascending,
                                        ));
                                        ui.close();
                                    }
                                    let is_desc = app_state.sort_files == &SortType::FileName
                                        && app_state.sort_order == &SortOrder::Descending;
                                    if ui
                                        .radio(
                                            is_desc,
                                            self.tr(app_state.language, "降順", "Descending"),
                                        )
                                        .clicked()
                                    {
                                        commands.push(UiCommand::SetSortAndOrder(
                                            SortType::FileName,
                                            SortOrder::Descending,
                                        ));
                                        ui.close();
                                    }
                                },
                            );
                            ui.menu_button(
                                self.tr(app_state.language, "更新日時", "Modified Date"),
                                |ui| {
                                    let is_asc = app_state.sort_files == &SortType::ModifiedDate
                                        && app_state.sort_order == &SortOrder::Ascending;
                                    if ui
                                        .radio(
                                            is_asc,
                                            self.tr(app_state.language, "昇順", "Ascending"),
                                        )
                                        .clicked()
                                    {
                                        commands.push(UiCommand::SetSortAndOrder(
                                            SortType::ModifiedDate,
                                            SortOrder::Ascending,
                                        ));
                                        ui.close();
                                    }
                                    let is_desc = app_state.sort_files == &SortType::ModifiedDate
                                        && app_state.sort_order == &SortOrder::Descending;
                                    if ui
                                        .radio(
                                            is_desc,
                                            self.tr(app_state.language, "降順", "Descending"),
                                        )
                                        .clicked()
                                    {
                                        commands.push(UiCommand::SetSortAndOrder(
                                            SortType::ModifiedDate,
                                            SortOrder::Descending,
                                        ));
                                        ui.close();
                                    }
                                },
                            );
                            ui.menu_button(
                                self.tr(app_state.language, "作成日時", "Creation Date"),
                                |ui| {
                                    let is_asc = app_state.sort_files == &SortType::CreationDate
                                        && app_state.sort_order == &SortOrder::Ascending;
                                    if ui
                                        .radio(
                                            is_asc,
                                            self.tr(app_state.language, "昇順", "Ascending"),
                                        )
                                        .clicked()
                                    {
                                        commands.push(UiCommand::SetSortAndOrder(
                                            SortType::CreationDate,
                                            SortOrder::Ascending,
                                        ));
                                        ui.close();
                                    }
                                    let is_desc = app_state.sort_files == &SortType::CreationDate
                                        && app_state.sort_order == &SortOrder::Descending;
                                    if ui
                                        .radio(
                                            is_desc,
                                            self.tr(app_state.language, "降順", "Descending"),
                                        )
                                        .clicked()
                                    {
                                        commands.push(UiCommand::SetSortAndOrder(
                                            SortType::CreationDate,
                                            SortOrder::Descending,
                                        ));
                                        ui.close();
                                    }
                                },
                            );
                        },
                    );

                    ui.menu_button(self.tr(app_state.language, "言語", "Language"), |ui| {
                        if ui
                            .radio(
                                app_state.language == &crate::settings::Language::English,
                                "English",
                            )
                            .clicked()
                        {
                            commands
                                .push(UiCommand::SetLanguage(crate::settings::Language::English));
                            ui.close();
                        }
                        if ui
                            .radio(
                                app_state.language == &crate::settings::Language::Japanese,
                                "日本語",
                            )
                            .clicked()
                        {
                            commands
                                .push(UiCommand::SetLanguage(crate::settings::Language::Japanese));
                            ui.close();
                        }
                    });

                    let mut file_list_expanded = app_state.file_list_pane_expanded;
                    if ui
                        .checkbox(
                            &mut file_list_expanded,
                            self.tr(
                                app_state.language,
                                "ファイル一覧の列を開く",
                                "Expand file list pane",
                            ),
                        )
                        .changed()
                    {
                        commands.push(UiCommand::SetPaneExpanded(
                            Pane::FileList,
                            file_list_expanded,
                        ));
                    }
                    let mut tag_pane_expanded = app_state.tag_pane_expanded;
                    if ui
                        .checkbox(
                            &mut tag_pane_expanded,
                            self.tr(app_state.language, "タグの列を開く", "Expand tag pane"),
                        )
                        .changed()
                    {
                        commands.push(UiCommand::SetPaneExpanded(Pane::Tags, tag_pane_expanded));
                    }

                    let mut max_mem_mb = *app_state.max_load_use_memory / (1024 * 1024);
                    let slider =
                        egui::Slider::new(&mut max_mem_mb, 10..=app_state.max_cache_mb_upper_limit)
                            .text(self.tr(
                                app_state.language,
                                "最大キャッシュ (MB)",
                                "Max Cache (MB)",
                            ));
                    if ui.add(slider).changed() {
                        commands.push(UiCommand::SetMaxMemory(max_mem_mb * 1024 * 1024));
                    }
                });
            });
        });
        commands
    }

    /// アプリケーションのサイドパネル（漫画ファイルリスト）を構築します。
    fn side_panel(
        &mut self,
        ui: &mut egui::Ui,
        app_state: &mut ComicViewerAppState,
        thumb_height: f32,
    ) -> Vec<UiCommand> {
        // 折りたたみ済みなら細いストリップだけを表示する
        if !app_state.file_list_pane_expanded {
            return self.collapsed_strip(
                ui,
                app_state,
                Pane::FileList,
                "ファイル一覧",
                "File List",
            );
        }
        let mut commands = Vec::new();
        let screen_width = ui.available_width();
        let side_min_width = screen_width * 0.02;
        let central_min_width = screen_width * 0.03;
        let side_max_width = screen_width - central_min_width;

        egui::Panel::left("side_panel")
            .default_size(250.0)
            .min_size(side_min_width)
            .max_size(side_max_width)
            .resizable(true)
            .show(ui, |ui| {
                self.pane_header(
                    ui,
                    app_state,
                    Pane::FileList,
                    "ファイル一覧",
                    "File List",
                    &mut commands,
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("🔍");
                    // 親パネルのサイズを強制せずに、現在のパネル幅に合わせて伸縮させます。
                    ui.add(
                        egui::TextEdit::singleline(app_state.file_filter)
                            .hint_text(self.tr(
                                app_state.language,
                                "ファイル名を検索...",
                                "Search files...",
                            ))
                            .desired_width(ui.available_width() - 40.0),
                    );
                    if ui
                        .button("×")
                        .on_hover_text(self.tr(app_state.language, "検索をクリア", "Clear search"))
                        .clicked()
                    {
                        app_state.file_filter.clear();
                    }
                });
                ui.add_space(4.0);
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if let Some(directory) = &app_state.directory {
                        let mut scroll_to_path = None;
                        if let Some(cf) = &app_state.content_file {
                            if self.last_selected_path.as_ref() != Some(&cf.path) {
                                scroll_to_path = Some(cf.path.clone());
                                self.last_selected_path = Some(cf.path.clone());
                            }
                        } else {
                            self.last_selected_path = None;
                        }

                        let filter = app_state.file_filter.to_lowercase();
                        // ファイル名フィルタ × タグクエリで絞り込む(ナビゲーションと同じ判定)。
                        let filtered_files = directory.files.iter().filter(|path| {
                            file_matches_filters(path, &filter, app_state.query_result)
                        });

                        for path in filtered_files {
                            let file_name = path.file_name().unwrap_or_default().to_string_lossy();
                            let is_selected = app_state
                                .content_file
                                .as_ref()
                                .is_some_and(|cf| cf.path == *path);
                            let thumb_path = ThumbnailManager::get_thumbnail_path(path);

                            let row_height = thumb_height.max(24.0);
                            let (rect, response) = ui.allocate_at_least(
                                egui::vec2(ui.available_width(), row_height),
                                egui::Sense::click(),
                            );

                            if ui.is_rect_visible(rect) {
                                let visuals =
                                    ui.style().interact_selectable(&response, is_selected);
                                if is_selected || response.hovered() {
                                    ui.painter().rect_filled(
                                        rect,
                                        visuals.corner_radius,
                                        visuals.bg_fill,
                                    );
                                }

                                let mut child_ui = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(rect)
                                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                                );
                                child_ui.add_space(4.0);

                                // サムネイル表示エリア（固定サイズでアライメントを確保）
                                let (thumb_rect, _) = child_ui.allocate_exact_size(
                                    egui::vec2(thumb_height, thumb_height),
                                    egui::Sense::hover(),
                                );
                                let mut thumb_ui = child_ui.new_child(
                                    egui::UiBuilder::new().max_rect(thumb_rect).layout(
                                        egui::Layout::centered_and_justified(
                                            egui::Direction::LeftToRight,
                                        ),
                                    ),
                                );

                                if let Some(tp) = thumb_path {
                                    if tp.exists() {
                                        thumb_ui.add(
                                            egui::Image::new(format!("file://{}", tp.display()))
                                                .max_size(egui::vec2(thumb_height, thumb_height))
                                                .corner_radius(2.0),
                                        );
                                    } else {
                                        thumb_ui.painter().rect_filled(
                                            thumb_rect,
                                            2.0,
                                            ui.visuals().faint_bg_color,
                                        );
                                    }
                                }
                                child_ui.add_space(8.0);
                                child_ui.label(
                                    egui::RichText::new(file_name).color(visuals.fg_stroke.color),
                                );
                            }

                            if response.clicked() {
                                commands.push(UiCommand::OpenFile(path.clone()));
                            }
                            if Some(path) == scroll_to_path.as_ref() {
                                response.scroll_to_me(Some(egui::Align::TOP));
                            }
                        }
                    } else {
                        ui.label(self.tr(
                            app_state.language,
                            "ディレクトリが選択されていません。",
                            "No directory selected.",
                        ));
                        self.last_selected_path = None;
                    }
                });
            });
        commands
    }

    /// 列(ペイン)のヘッダー行を構築します。見出しと、列を折りたたむ « ボタンを並べます。
    fn pane_header(
        &self,
        ui: &mut egui::Ui,
        app_state: &ComicViewerAppState,
        pane: Pane,
        title_ja: &str,
        title_en: &str,
        commands: &mut Vec<UiCommand>,
    ) {
        ui.horizontal(|ui| {
            ui.heading(self.tr(app_state.language, title_ja, title_en));
            if ui
                .small_button("«")
                .on_hover_text(format!(
                    "{} {}",
                    self.tr(app_state.language, title_ja, title_en),
                    self.tr(app_state.language, "の列を閉じる", "pane: collapse")
                ))
                .clicked()
            {
                commands.push(UiCommand::SetPaneExpanded(pane, false));
            }
        });
    }

    /// 折りたたみ済みの列を細いストリップとして描画します。» ボタンで再展開できます。
    fn collapsed_strip(
        &mut self,
        ui: &mut egui::Ui,
        app_state: &ComicViewerAppState,
        pane: Pane,
        title_ja: &str,
        title_en: &str,
    ) -> Vec<UiCommand> {
        let mut commands = Vec::new();
        let hover_text = format!(
            "{} {}",
            self.tr(app_state.language, title_ja, title_en),
            self.tr(app_state.language, "の列を開く", "pane: expand")
        );
        egui::Panel::left(pane.collapsed_panel_id())
            .default_size(COLLAPSED_PANE_WIDTH)
            .resizable(false)
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    if ui.small_button("»").on_hover_text(hover_text).clicked() {
                        commands.push(UiCommand::SetPaneExpanded(pane, true));
                    }
                });
            });
        commands
    }

    /// タグペイン(現在のファイル情報・クエリバー・タグ一覧)を構築します。
    ///
    /// ファイル一覧ペインの右側に独立したペインとして配置し、幅を変更できます。
    fn tags_panel(
        &mut self,
        ui: &mut egui::Ui,
        app_state: &mut ComicViewerAppState,
    ) -> Vec<UiCommand> {
        // 折りたたみ済みなら細いストリップだけを表示する
        if !app_state.tag_pane_expanded {
            return self.collapsed_strip(ui, app_state, Pane::Tags, "タグ", "Tags");
        }
        let mut commands = Vec::new();
        egui::Panel::left("tags_panel")
            .default_size(220.0)
            .min_size(120.0)
            .max_size(480.0)
            .resizable(true)
            .show(ui, |ui| {
                self.pane_header(ui, app_state, Pane::Tags, "タグ", "Tags", &mut commands);
                ui.add_space(4.0);
                commands.extend(self.file_info(ui, app_state));
                ui.separator();
                commands.extend(self.query_bar(ui, app_state));
                ui.add_space(4.0);
                // タグ一覧は開閉できる(検索ボックス・選択中チップ・一覧をまとめて格納)。
                egui::CollapsingHeader::new(self.tr(app_state.language, "タグ一覧", "Tag List"))
                    .id_salt("tag_list_header")
                    .default_open(true)
                    .show(ui, |ui| {
                        commands.extend(self.tag_list(ui, app_state));
                    });
            });
        commands
    }

    /// クエリバー(AND / OR 切替と SQL ライク入力)を構築します。
    fn query_bar(
        &mut self,
        ui: &mut egui::Ui,
        app_state: &mut ComicViewerAppState,
    ) -> Vec<UiCommand> {
        let mut commands = Vec::new();
        ui.horizontal(|ui| {
            let mode = *app_state.query_mode;
            if ui
                .selectable_label(mode == QueryMode::And, "AND")
                .on_hover_text(self.tr(
                    app_state.language,
                    "選択タグをすべて含む",
                    "Match all selected tags",
                ))
                .clicked()
            {
                commands.push(UiCommand::SetQueryMode(QueryMode::And));
            }
            if ui
                .selectable_label(mode == QueryMode::Or, "OR")
                .on_hover_text(self.tr(
                    app_state.language,
                    "選択タグのいずれかを含む",
                    "Match any selected tag",
                ))
                .clicked()
            {
                commands.push(UiCommand::SetQueryMode(QueryMode::Or));
            }
            let response = ui.add(
                egui::TextEdit::singleline(app_state.query_text)
                    .hint_text(self.tr(
                        app_state.language,
                        "tag = '...' AND / OR ...",
                        "tag = '...' AND / OR ...",
                    ))
                    .desired_width(ui.available_width() - 24.0),
            );
            // Enter で確定したときにパースして適用する(失敗時はエラー表示)。
            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                commands.push(UiCommand::ApplyQueryText);
            }
            if !app_state.query_text.is_empty()
                && ui
                    .button("×")
                    .on_hover_text(self.tr(app_state.language, "クエリをクリア", "Clear query"))
                    .clicked()
            {
                commands.push(UiCommand::ClearQuery);
            }
        });
        if let Some(error) = app_state.query_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        commands
    }

    /// タグ一覧(頻度降順)を構築します。
    ///
    /// - 検索ボックスで絞り込む(大文字小文字を区別しない部分一致、空白区切りは AND)。
    ///   Enter で先頭の候補を選択できる。
    /// - 選択中のタグは一覧の上にチップとして並べ、`×` で即解除できる。
    /// - 一覧は表示行のみを構築する([`egui::ScrollArea::show_rows`])ことで、
    ///   タグが大量でもフレームごとの描画コストを抑える。
    fn tag_list(
        &mut self,
        ui: &mut egui::Ui,
        app_state: &mut ComicViewerAppState,
    ) -> Vec<UiCommand> {
        let mut commands = Vec::new();

        // 検索ボックス
        ui.horizontal(|ui| {
            ui.label("🔍");
            let response = ui.add(
                egui::TextEdit::singleline(app_state.tag_filter)
                    .hint_text(self.tr(
                        app_state.language,
                        "タグを検索 (空白区切り AND)...",
                        "Search tags (space = AND)...",
                    ))
                    .desired_width(ui.available_width() - 24.0),
            );
            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                if let Some(first) = self.first_visible_tag(app_state) {
                    commands.push(UiCommand::SelectTag(first));
                }
            }
            if !app_state.tag_filter.is_empty()
                && ui
                    .button("×")
                    .on_hover_text(self.tr(
                        app_state.language,
                        "タグの検索をクリア",
                        "Clear tag search",
                    ))
                    .clicked()
            {
                app_state.tag_filter.clear();
            }
        });

        // 選択中のタグ(検索に関係なく常に表示、× で解除)
        if !app_state.selected_tags.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label(self.tr(app_state.language, "選択中:", "Selected:"));
                for key in app_state.selected_tags {
                    let display = app_state
                        .tag_summary
                        .iter()
                        .find(|tag| tag.key == *key)
                        .map(|tag| tag.display.as_str())
                        .unwrap_or(key.as_str());
                    let chip = egui::Label::new(format!("{display} ×"))
                        .sense(egui::Sense::click())
                        .selectable(false);
                    if ui
                        .add(chip)
                        .on_hover_text(self.tr(
                            app_state.language,
                            "クリックで解除",
                            "Click to remove",
                        ))
                        .clicked()
                    {
                        commands.push(UiCommand::ToggleTag(key.clone()));
                    }
                }
            });
        }

        // 絞り込み条件(小文字化・空白区切り AND)
        let terms: Vec<String> = app_state
            .tag_filter
            .split_whitespace()
            .map(|term| term.to_lowercase())
            .collect();
        let summary = app_state.tag_summary;
        if summary.is_empty() {
            ui.label(self.tr(app_state.language, "タグがありません", "No tags"));
            return commands;
        }
        // 検索時だけ一致インデックスを作る(未検索なら確保せずに直接参照する)
        let matched: Vec<usize> = if terms.is_empty() {
            Vec::new()
        } else {
            summary
                .iter()
                .enumerate()
                .filter(|(_, tag)| terms.iter().all(|term| tag.key.contains(term.as_str())))
                .map(|(index, _)| index)
                .collect()
        };
        let total = if terms.is_empty() {
            summary.len()
        } else {
            matched.len()
        };
        ui.label(format!(
            "{} {}",
            total,
            self.tr(app_state.language, "件", "tags")
        ));
        if total == 0 {
            ui.label(self.tr(
                app_state.language,
                "一致するタグがありません",
                "No matching tags",
            ));
            return commands;
        }

        // 表示行のみを構築する(大量のタグでも描画コストを抑える)
        let row_height = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, row_height, total, |ui, row_range| {
                for row in row_range {
                    let tag = &summary[if terms.is_empty() { row } else { matched[row] }];
                    let is_selected = app_state.selected_tags.contains(&tag.key);
                    let label = format!("{} ({})", tag.display, tag.count);
                    if ui.selectable_label(is_selected, label).clicked() {
                        commands.push(UiCommand::ToggleTag(tag.key.clone()));
                    }
                }
            });
        commands
    }

    /// 検索条件に一致する先頭のタグキーを返す(未検索なら一覧の先頭)。
    fn first_visible_tag(&self, app_state: &ComicViewerAppState) -> Option<String> {
        let terms: Vec<String> = app_state
            .tag_filter
            .split_whitespace()
            .map(|term| term.to_lowercase())
            .collect();
        app_state
            .tag_summary
            .iter()
            .find(|tag| terms.iter().all(|term| tag.key.contains(term.as_str())))
            .map(|tag| tag.key.clone())
    }

    /// 表示中ファイルの情報(タイトル・タグ・フィールド)を構築します。
    ///
    /// ヘッダーで開閉できます。開いたときの高さはペインの高さの約 30%
    /// ([`FILE_INFO_HEIGHT_RATIO`])とし、内容は内部でスクロールさせます。
    /// タグチップをクリックすると、そのタグで絞り込みをトグルできます。
    fn file_info(
        &mut self,
        ui: &mut egui::Ui,
        app_state: &mut ComicViewerAppState,
    ) -> Vec<UiCommand> {
        let mut commands = Vec::new();
        egui::CollapsingHeader::new(self.tr(app_state.language, "ファイル情報", "File Info"))
            .id_salt("file_info_header")
            .default_open(true)
            .show(ui, |ui| {
                let Some(doc) = &app_state.current_metadata else {
                    ui.label(self.tr(app_state.language, "メタデータはありません", "No metadata"));
                    return;
                };
                let height = (ui.available_height() * FILE_INFO_HEIGHT_RATIO).max(80.0);
                egui::ScrollArea::vertical()
                    .id_salt("file_info_scroll")
                    .min_scrolled_height(height)
                    .max_height(height)
                    .show(ui, |ui| {
                        if let Some(title) = doc.title() {
                            ui.add(egui::Label::new(title).wrap());
                        } else {
                            ui.label(self.tr(app_state.language, "(タイトルなし)", "(no title)"));
                        }
                        ui.add_space(2.0);
                        if doc.tags.is_empty() {
                            ui.label(self.tr(app_state.language, "タグなし", "No tags"));
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                for tag in &doc.tags {
                                    let key = tag.key();
                                    let is_selected = app_state.selected_tags.contains(&key);
                                    if ui.selectable_label(is_selected, tag.display()).clicked() {
                                        commands.push(UiCommand::ToggleTag(key));
                                    }
                                }
                            });
                        }
                        // タイトル以外のフィールドを「キー: 値」で列挙する(長い値は切り詰める)
                        let has_fields = doc
                            .fields
                            .keys()
                            .any(|key| key != "title" && key != "Title");
                        if has_fields {
                            ui.separator();
                            for (key, value) in &doc.fields {
                                if key == "title" || key == "Title" {
                                    continue;
                                }
                                let value = match value {
                                    serde_json::Value::String(text) => text.clone(),
                                    other => other.to_string(),
                                };
                                let line = format!("{key}: {value}");
                                let line = truncate_chars(&line, FIELD_VALUE_MAX_CHARS);
                                ui.add(egui::Label::new(line).wrap());
                            }
                        }
                    });
            });
        commands
    }

    /// アプリケーションの中央パネル（画像表示領域）を構築します。
    fn central_panel(&mut self, ui: &mut egui::Ui, app_state: &mut ComicViewerAppState) {
        let response = egui::CentralPanel::default()
            .show(ui, |ui| {
                if let Some(image_handle) = &app_state.current_image_handle {
                    let image_widget = egui::Image::new(image_handle)
                        .bg_fill(ui.style().visuals.panel_fill)
                        .max_size(ui.available_size());

                    ui.centered_and_justified(|ui| {
                        ui.add(image_widget);
                    });
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.label(self.tr(
                            app_state.language,
                            "画像をドラッグ＆ドロップするか、ファイルメニューから開いてください。",
                            "Drag & drop images or open from File menu.",
                        ));
                    });
                }
            })
            .response;
        *app_state.is_pointer_over_central_panel = response.hovered();
    }

    /// アプリケーションの下部パネル（ページスライダー）を構築します。
    fn bottom_panel(
        &mut self,
        ui: &mut egui::Ui,
        app_state: &mut ComicViewerAppState,
    ) -> Vec<UiCommand> {
        let mut commands = Vec::new();
        egui::Panel::bottom("bottom_panel").show(ui, |ui| {
            ui.horizontal(|ui| {
                let (current_file_label, current_page, max_pages) =
                    if let Some(file) = &app_state.content_file {
                        let name = file.path.file_name().unwrap_or_default().to_string_lossy();
                        let (current, total) = match &file.file_type {
                            FileType::Zip(zip_file) if !zip_file.entries.is_empty() => {
                                (*app_state.current_page_index, zip_file.entries.len())
                            }
                            _ => (0, 1),
                        };
                        (name.to_string(), current, total)
                    } else {
                        (
                            self.tr(
                                app_state.language,
                                "ファイルが開かれていません",
                                "No file open",
                            )
                            .to_string(),
                            0,
                            1,
                        )
                    };

                ui.label(current_file_label);

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!("{}/{}", current_page + 1, max_pages));

                    let mut page_slider_index = *app_state.current_page_index;
                    let slider =
                        egui::Slider::new(&mut page_slider_index, 0..=max_pages.saturating_sub(1))
                            .text(self.tr(app_state.language, "ページ", "Page"))
                            .show_value(false);

                    if ui.add_enabled(max_pages > 1, slider).changed() {
                        commands.push(UiCommand::ChangePage(page_slider_index));
                    }
                });
            });
        });
        commands
    }
}

/// ファイル情報領域の高さの割合(ペインの高さに対する比率)。
const FILE_INFO_HEIGHT_RATIO: f32 = 0.3;
/// ファイル情報に表示するフィールド値の最大文字数(超過分は省略)。
const FIELD_VALUE_MAX_CHARS: usize = 200;

/// 文字列を指定文字数で切り詰め、超過時は末尾に省略記号を付ける。
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max).collect();
    truncated.push('…');
    truncated
}

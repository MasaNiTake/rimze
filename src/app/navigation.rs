//! 前/次コンテンツへの移動（ページ送り・ファイル移動・コンテナ移動）。
//!
//! ZIP 内のページ送り → 同一ディレクトリ内の前後ファイル → 親ディレクトリ内の
//! 前後コンテナ、の順で移動先を決定する。

use super::*;
use crate::content::FileType;
use std::path::PathBuf;
use tracing::debug;

impl MyApp {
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
    pub(super) fn show_next_content(&mut self) {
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
    pub(super) fn show_previous_content(&mut self) {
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

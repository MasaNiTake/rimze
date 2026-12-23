//! RIMZE - 画像ビューアアプリケーションのエントリーポイント。
//!
//! アプリケーション本体（状態管理・UI 更新・読み込み・表示・プリフェッチ・移動）は
//! [`app`] モジュールに実装されている。

mod app;
mod content;
mod metadata;
mod settings;
mod thumbnail;
mod view;

use app::MyApp;
use tracing::info;
use tracing_subscriber::EnvFilter;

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
        viewport: eframe::egui::ViewportBuilder::default()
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

//! [`content`](super) モジュールの単体テスト。
//!
//! 実装（`src/content.rs`）からテストを分離するため、`mod tests;` として
//! 読み込まれる。`use super::*;` により親モジュールの非公開アイテム
//! （`ImageCache` のウィンドウサイズ等）にもアクセスできる。

use super::*;

/// テスト用の一時ディレクトリを作成するヘルパ（tempfile クレートを避け、
/// 一意なディレクトリ名で作成する）。
fn create_test_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rimze_test_{}_{}",
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// [`ComicLoader::list_directory_paths`] が、エントリの `file_type()` 判定で
/// サブディレクトリとサポート対象ファイル（画像・ZIP）を正しく列挙し、
/// 未対応拡張子のファイルを除外することを確認する回帰テスト。
#[tokio::test]
async fn test_list_directory_paths_includes_directories_and_supported_files() {
    let dir = create_test_dir("list");
    std::fs::create_dir(dir.join("subdir")).unwrap();
    std::fs::write(dir.join("image.png"), b"dummy").unwrap();
    std::fs::write(dir.join("archive.zip"), b"dummy").unwrap();
    std::fs::write(dir.join("unsupported.txt"), b"dummy").unwrap();

    let loader = ComicLoader::new();
    let paths = loader
        .list_directory_paths(&dir, &SortType::FileName, &SortOrder::Ascending)
        .await
        .unwrap();

    assert!(
        paths.contains(&dir.join("subdir")),
        "サブディレクトリが列挙されるはず"
    );
    assert!(
        paths.contains(&dir.join("image.png")),
        "画像ファイルが列挙されるはず"
    );
    assert!(
        paths.contains(&dir.join("archive.zip")),
        "ZIP ファイルが列挙されるはず"
    );
    assert!(
        !paths.iter().any(|p| {
            p.file_name()
                .is_some_and(|n| n == std::ffi::OsStr::new("unsupported.txt"))
        }),
        "未対応拡張子のファイルは除外されるはず"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// [`TaskGuard`] が世代更新（新しいファイル選択）を検出できることを確認するテスト。
#[test]
fn test_task_guard_cancelled_on_generation_change() {
    let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let guard = TaskGuard::new(counter.clone(), 0);
    assert!(!guard.is_cancelled(), "同一世代では取り消されない");

    // 世代が進む（新しいファイルが選択された）と古いガードは取り消される。
    counter.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    assert!(guard.is_cancelled(), "世代更新後は取り消される");

    // 新しい世代で作ったガードは取り消されない。
    let new_guard = TaskGuard::new(counter.clone(), 1);
    assert!(!new_guard.is_cancelled());
}

/// テスト用に連番の `CacheKey::File` を作成するヘルパ。
fn key(n: u32) -> CacheKey {
    CacheKey::File(std::path::PathBuf::from(format!("/tmp/{}.png", n)))
}

/// 指定バイト数のダミーデータを `Arc<Vec<u8>>` で作成するヘルパ。
fn data(size: usize) -> Arc<Vec<u8>> {
    Arc::new(vec![0u8; size])
}

#[test]
fn test_lru_eviction_on_insert() {
    // 上限 100 バイト。各エントリ 30 バイト。
    // 3 エントリ（計 90）までは入る。4 つ目で最古が evict される。
    let mut cache = ImageCache::new(100);
    cache.insert(key(1), data(30));
    cache.insert(key(2), data(30));
    cache.insert(key(3), data(30));
    assert_eq!(cache.current_memory_usage(), 90);

    // さらに挿入。最古の key(1) が evict され、全体は 90 バイトを維持するはず。
    cache.insert(key(4), data(30));
    assert_eq!(cache.current_memory_usage(), 90);
    assert!(
        cache.get(&key(1)).is_none(),
        "key(1) は LRU 古い順に evict 済み"
    );
    assert!(cache.get(&key(2)).is_some());
    assert!(cache.get(&key(3)).is_some());
    assert!(cache.get(&key(4)).is_some());
}

#[test]
fn test_get_updates_lru_order() {
    // 上限 90 バイト。3 エントリ × 30 バイトでぴったり。
    let mut cache = ImageCache::new(90);
    cache.insert(key(1), data(30));
    cache.insert(key(2), data(30));
    cache.insert(key(3), data(30));

    // key(1) をアクセスして MRU 化する（LRU 順序が更新されることの検証）。
    let _ = cache.get(&key(1));

    // 新規挿入で evict が走る。最古は key(2) のはず（key(1) はアクセス済みで MRU 側）。
    cache.insert(key(4), data(30));
    assert!(
        cache.get(&key(2)).is_none(),
        "key(2) が LRU 古い順に evict されるはず"
    );
    assert!(
        cache.get(&key(1)).is_some(),
        "key(1) は get 済みのため残るはず"
    );
    assert!(cache.get(&key(4)).is_some());
}

#[test]
fn test_set_max_memory_usage_evicts() {
    let mut cache = ImageCache::new(120);
    cache.insert(key(1), data(30));
    cache.insert(key(2), data(30));
    cache.insert(key(3), data(30));
    assert_eq!(cache.current_memory_usage(), 90);

    // 上限を 50 に下げる。超過分（90 > 50）を LRU 古い順に即時 evict。
    // 30 バイト×1つ evict -> 60（まだ > 50）。もう1つ evict -> 30（<= 50）。
    cache.set_max_memory_usage(50);
    assert!(
        cache.current_memory_usage() <= 50,
        "上限下げ後に即時 evict され、使用量は新しい上限以下になるはず"
    );
    // key(1), key(2) が evict され、最も新しい key(3) が残るはず。
    assert!(cache.get(&key(1)).is_none());
    assert!(cache.get(&key(2)).is_none());
    assert!(cache.get(&key(3)).is_some());
}

#[test]
fn test_compute_prefetch_keys() {
    let mut cache = ImageCache::new(1000);
    // テスト用に小さいウィンドウサイズを明示的に設定（実運用は 1000/1000）。
    cache.window_size_prev = 5;
    cache.window_size_next = 10;
    let all_keys: Vec<CacheKey> = (0..20).map(key).collect();
    let center = key(10);

    // ウィンドウ内のいくつかのキーを事前にキャッシュに投入（center 含む）。
    cache.insert(key(8), data(10));
    cache.insert(key(9), data(10));
    cache.insert(key(10), data(10)); // center 自体

    let prefetch = cache.compute_prefetch_keys(&center, &all_keys);

    // ウィンドウ範囲: start = 10 - 5 = 5, end = min(10 + 10, 19) = 19（添字 5..=19）。
    // 既存キャッシュ（key(8), key(9), key(10)）は除外される。
    assert!(!prefetch.contains(&key(8)), "既存キーは除外される");
    assert!(!prefetch.contains(&key(9)), "既存キーは除外される");
    assert!(
        !prefetch.contains(&key(10)),
        "center 自体も既存なので除外される"
    );

    // 範囲外（例: key(2)）は含まれない。
    assert!(!prefetch.contains(&key(2)), "ウィンドウ範囲外は含まれない");

    // 範囲内で未キャッシュのキーは含まれる。
    assert!(prefetch.contains(&key(5)), "範囲内・未キャッシュは含まれる");
    assert!(prefetch.contains(&key(19)), "範囲の右端も含まれる");
}

use audiobook_player::catalog::{
    load_catalog_from_source, pack_and_sign_abidx, AbidxBuilder,
};
use audiobook_player::scanner::scan_library_dir;
use audiobook_player::storage::{load_library, save_library};
use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use std::path::PathBuf;
use std::time::Instant;

fn run_50k_catalog_benchmark() {
    println!("=== P2P ABIDX Catalog Benchmark (50,000 books) ===");
    let t0 = Instant::now();
    let mut builder = AbidxBuilder::new();

    let authors = [
        "Бушков Александр Александрович",
        "Маккаммон Роберт Рик",
        "Стругацкий Аркадий Натанович",
        "Лукьяненко Сергей Васильевич",
        "Кинг Стивен",
        "Азимов Айзек",
        "Герберт Фрэнк",
        "Сапковский Анджей",
    ];
    let narrators = [
        "Заборовский Юрий",
        "Булдаков Олег",
        "Клюквин Александр",
        "Чонишвили Сергей",
        "Князев Игорь",
        "Федорчук Станислав",
    ];
    let forums = ["Фантастика", "Триллер", "Космоопера", "Фэнтези"];

    for i in 0..50_000u32 {
        let mut ih = [0u8; 20];
        ih[0..4].copy_from_slice(&i.to_le_bytes());
        let title = format!("Хроники дальних миров — Том #{}", i + 1);
        builder.add_book(
            100_000 + i,
            ih,
            &title,
            authors[(i as usize) % authors.len()],
            narrators[(i as usize) % narrators.len()],
            forums[(i as usize) % forums.len()],
            2005 + (i % 21) as u16,
            28_800 + (i % 72_000),
            350_000_000 + (i as u64) * 1024,
            1,
            48,
            1 + (i % 20) as u16,
            70 + (i % 30) as u8,
        );
    }

    let archive = builder.build();
    println!(
        "Built 50,000 records in {:?} (authors={}, readers={}, forums={})",
        t0.elapsed(),
        archive.authors.len(),
        archive.readers.len(),
        archive.forums.len(),
    );

    let mut csprng = OsRng;
    let publisher_key = SigningKey::generate(&mut csprng);
    let pub_bytes = publisher_key.verifying_key().to_bytes();

    let t_pack = Instant::now();
    let packet = pack_and_sign_abidx(&archive, &publisher_key, 9).unwrap();
    println!(
        "Packed (rkyv + zstd-9) + Ed25519 signed in {:?} -> {} bytes ({:.2} KB)",
        t_pack.elapsed(),
        packet.len(),
        packet.len() as f64 / 1024.0
    );

    let tmp_dir = std::env::temp_dir().join("abidx_bench");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let zst_path = tmp_dir.join("bench.abidx.zst");
    std::fs::write(&zst_path, &packet).unwrap();

    let t_verify = Instant::now();
    let mapped = load_catalog_from_source(&zst_path, &tmp_dir, Some(&pub_bytes)).unwrap();
    println!(
        "Verified Ed25519 + unpacked & mmap 50,000 books in {:?}",
        t_verify.elapsed()
    );

    let t_search = Instant::now();
    let hits = mapped.search("клюквин 4999", 1, 1);
    println!(
        "SIMD substring search ('клюквин 4999') across 50,000 books: {} hits in {:?}",
        hits.len(),
        t_search.elapsed()
    );
}

fn main() {
    let arg1 = std::env::args().nth(1).unwrap_or_default();
    if arg1 == "--test-real-catalog" {
        let cat_path = std::env::args()
            .nth(2)
            .map(PathBuf::from)
            .or_else(|| audiobook_player::catalog::find_default_catalog_file(&[]))
            .expect("catalog file not found; pass path as argument or set AUDIOBOOK_CATALOG");
        let cache_dir = std::env::temp_dir().join("abidx_real_test");
        let pk = audiobook_player::catalog::default_publisher_pubkey();
        let t0 = Instant::now();
        let mapped = load_catalog_from_source(&cat_path, &cache_dir, pk.as_ref()).expect("failed to open real catalog");
        println!("Loaded & verified real catalog: {} books in {:?}", mapped.book_count, t0.elapsed());
        let t1 = Instant::now();
        let hits = mapped.search("стругацкий", 0, 1);
        println!("Search 'стругацкий' (min_seeders=1): {} hits in {:?}", hits.len(), t1.elapsed());
        for idx in hits.iter().take(5) {
            if let Some(b) = mapped.get_book(*idx) {
                println!("  - [{}] {} — {} (Чтец: {}, Сиды: {}, Кодек: {})", b.id, b.author, b.title, b.reader, b.seeders, audiobook_player::catalog::codec_label(b.codec));
            }
        }
        return;
    }
    if arg1 == "--bench-catalog" {
        run_50k_catalog_benchmark();
        return;
    }

    let root = if arg1.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(arg1)
    };
    let cache_path = PathBuf::from("library.bin");

    let start = Instant::now();
    let old_cache = load_library(&cache_path);
    let cache = scan_library_dir(&root, old_cache.as_ref());
    save_library(&cache_path, &cache).expect("failed to save cache");
    let elapsed = start.elapsed();

    println!("=== Scanned {} books in {:?} ===", cache.books.len(), elapsed);
    for (idx, b) in cache.books.iter().enumerate() {
        let ser = match (&b.series, &b.series_index) {
            (Some(s), Some(i)) => format!(" [{s} #{i}]"),
            (Some(s), None) => format!(" [{s}]"),
            _ => String::new(),
        };
        println!(
            "{:02}. {} — {}{} | Чтец: {} | Файлов: {} | Глау: {}",
            idx + 1,
            b.author,
            b.title,
            ser,
            b.narrator,
            b.tracks.len(),
            b.chapters.len(),
        );
    }
}

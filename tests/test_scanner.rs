use audiobook_player::scanner::scan_library_dir;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

fn make_mp3_frame(srate_idx: u8, br_idx: u8, xing_frames: Option<u32>) -> Vec<u8> {
    // MPEG1 Layer3 (ver=3, layer=1), 44100Hz (sr_idx=0), 128kbps (br_idx=9) -> frame_size = 417 bytes
    let hdr = [0xFF, 0xFB, (br_idx << 4) | (srate_idx << 2), 0x00];
    let mut body = vec![0u8; 417 - 4];
    if let Some(frames) = xing_frames {
        body[32..36].copy_from_slice(b"Xing");
        body[36..40].copy_from_slice(&1u32.to_be_bytes());
        body[40..44].copy_from_slice(&frames.to_be_bytes());
    }
    let mut out = Vec::with_capacity(417);
    out.extend_from_slice(&hdr);
    out.extend_from_slice(&body);
    out
}

fn encode_cp1251(s: &str) -> Vec<u8> {
    s.chars().map(|c| {
        match c {
            'Ё' => 0xA8,
            'ё' => 0xB8,
            'Є' => 0xAA,
            'Ї' => 0xAF,
            'є' => 0xBA,
            'ї' => 0xBF,
            'І' => 0xB2,
            'і' => 0xB3,
            '№' => 0xB9,
            '\u{0410}'..='\u{044F}' => (0xC0 + (c as u32 - 0x0410)) as u8,
            _ if (c as u32) <= 0x7F => c as u8,
            _ => b'?',
        }
    }).collect()
}

fn make_id3v2_text(fid: &str, text: &str, cp1251: bool) -> Vec<u8> {
    let payload = if cp1251 {
        let mut p = vec![0u8]; // enc=0 (latin1/cp1251)
        p.extend_from_slice(&encode_cp1251(text));
        p
    } else {
        let mut p = vec![3u8]; // enc=3 (utf-8)
        p.extend_from_slice(text.as_bytes());
        p
    };
    let mut out = Vec::new();
    out.extend_from_slice(fid.as_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&[0, 0]); // flags
    out.extend_from_slice(&payload);
    out
}

fn write_test_mp3(
    path: &Path,
    tags: &[(&str, &str)],
    xing_frames: u32,
    cp1251: bool,
    id3v1: bool,
) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }

    let mut frames_bytes = Vec::new();
    if !tags.is_empty() && !id3v1 {
        for (k, v) in tags {
            frames_bytes.extend_from_slice(&make_id3v2_text(k, v, cp1251));
        }
    }

    let mut id3_hdr = Vec::new();
    if !frames_bytes.is_empty() {
        let sz = frames_bytes.len();
        let ss = [
            ((sz >> 21) & 0x7F) as u8,
            ((sz >> 14) & 0x7F) as u8,
            ((sz >> 7) & 0x7F) as u8,
            (sz & 0x7F) as u8,
        ];
        id3_hdr.extend_from_slice(b"ID3\x03\x00\x00");
        id3_hdr.extend_from_slice(&ss);
        id3_hdr.extend_from_slice(&frames_bytes);
    }

    let mut audio = make_mp3_frame(0, 9, Some(xing_frames));
    for _ in 0..5 {
        audio.extend_from_slice(&make_mp3_frame(0, 9, None));
    }

    let mut tail = Vec::new();
    if !tags.is_empty() && id3v1 {
        let mut v1 = vec![0u8; 128];
        v1[0..3].copy_from_slice(b"TAG");
        for (k, v) in tags {
            let bytes = encode_cp1251(v);
            match *k {
                "TIT2" => {
                    let len = bytes.len().min(30);
                    v1[3..3 + len].copy_from_slice(&bytes[..len]);
                }
                "TPE1" => {
                    let len = bytes.len().min(30);
                    v1[33..33 + len].copy_from_slice(&bytes[..len]);
                }
                "TALB" => {
                    let len = bytes.len().min(30);
                    v1[63..63 + len].copy_from_slice(&bytes[..len]);
                }
                "TYER" => {
                    let len = bytes.len().min(4);
                    v1[93..93 + len].copy_from_slice(&bytes[..len]);
                }
                _ => {}
            }
        }
        tail = v1;
    }

    let mut f = File::create(path).unwrap();
    f.write_all(&id3_hdr).unwrap();
    f.write_all(&audio).unwrap();
    f.write_all(&tail).unwrap();
}

#[test]
fn test_scanner_heuristics_and_grouping() {
    let tmp = std::env::temp_dir().join("audiobook_rust_test_suite");
    if tmp.exists() {
        let _ = fs::remove_dir_all(&tmp);
    }
    fs::create_dir_all(&tmp).unwrap();

    // 1. Single MP3 files in root:
    write_test_mp3(
        &tmp.join("Стругацкие - Пикник на обочине.mp3"),
        &[("TIT2", "Пикник на обочине"), ("TPE1", "Аркадий и Борис Стругацкие")],
        1000,
        true,
        false,
    );
    write_test_mp3(
        &tmp.join("Лем Станислав - Солярис.mp3"),
        &[("TIT2", "Солярис"), ("TPE1", "Станислав Лем"), ("TALB", "Солярис")],
        1200,
        false,
        true,
    );

    // 2. Flat directory with 12 MP3 tracks + cover.jpg:
    let flat = tmp.join("Айзек Азимов - Основание [Чтец Иванов, 2021]");
    for i in 1..=12 {
        let tr_name = format!("{i}_Айзек_Азимов_-_Основание_-_Глава_{i}.mp3");
        let trck = format!("{i}/12");
        write_test_mp3(
            &flat.join(&tr_name),
            &[("TALB", "Основание"), ("TPE1", "Айзек Азимов"), ("TRCK", &trck)],
            500,
            false,
            false,
        );
    }
    fs::write(flat.join("cover.jpg"), b"\xff\xd8\xff\xe0").unwrap();

    // 3. Multi-disc CD1 / CD2 / CD3:
    let multi_cd = tmp.join("Фрэнк Герберт - Дюна [Клюквин, 2019]");
    for cd in 1..=3 {
        for tr in 1..=3 {
            let tr_name = format!("0{tr}_Часть_{cd}_Глава_{tr}.mp3");
            write_test_mp3(
                &multi_cd.join(format!("CD{cd}")).join(&tr_name),
                &[("TALB", "Дюна"), ("TPE1", "Фрэнк Герберт")],
                400,
                false,
                false,
            );
        }
    }

    // 4. Series subdirectories: Ведьмак / 01. Последнее желание, 02. Меч Предназначения
    let ser_dir = tmp.join("Ведьмак");
    write_test_mp3(
        &ser_dir.join("01. Последнее желание [Кузнецов]").join("01.mp3"),
        &[("TPE1", "Анджей Сапковский")],
        800,
        false,
        false,
    );
    write_test_mp3(
        &ser_dir.join("01. Последнее желание [Кузнецов]").join("02.mp3"),
        &[("TPE1", "Анджей Сапковский")],
        800,
        false,
        false,
    );
    write_test_mp3(
        &ser_dir.join("02. Меч Предназначения [Кузнецов]").join("01.mp3"),
        &[("TPE1", "Анджей Сапковский")],
        900,
        false,
        false,
    );

    // 5. CD grabber junk names with disc subfolder: 1/01 Track 1 Unknown Artist Unknown Album...
    let junk_dir = tmp.join("Спектакль");
    write_test_mp3(
        &junk_dir.join("1").join("01 Track 1 Unknown Artist Unknown Album (25.02.2003 22 02 54.mp3"),
        &[],
        600,
        false,
        false,
    );
    write_test_mp3(
        &junk_dir.join("1").join("02 Track 2 Unknown Artist Unknown Album (25.02.2003 22 02 54.mp3"),
        &[],
        600,
        false,
        false,
    );

    // 6. Flat directory with title-number filenames and no TALB tag (e.g. Логово):
    let logovo_dir = tmp.join("Кунц Дин – Логово [Олег Булдаков]");
    for i in 1..=16 {
        let tr_name = format!("Дин КУНЦ - Логово {i:02}.mp3");
        let tit = format!("Логово {i:02}");
        write_test_mp3(
            &logovo_dir.join(&tr_name),
            &[("TPE1", "Дин КУНЦ"), ("TPE2", "Олег Булдаков"), ("TIT2", &tit)],
            400,
            false,
            false,
        );
    }
    fs::write(logovo_dir.join("логово.jpg"), b"\xff\xd8\xff\xe0").unwrap();

    // 7. Downloaded book placed directly in root_dir (or dir with subdirs) where files are "01. Чёрный Тюльпан.mp3"
    // and TIT2 holds chapter names ("Два брата", "Воспитанник Яна де Витта", "Погромщики"):
    let tulip_chapters = [
        (1, "Два брата"),
        (2, "Воспитанник Яна де Витта"),
        (3, "Погромщики"),
    ];
    for (idx, chap_name) in &tulip_chapters {
        let fname = format!("{:02}. Чёрный Тюльпан.mp3", idx);
        write_test_mp3(
            &tmp.join(&fname),
            &[("TPE1", "Александр Дюма"), ("TIT2", chap_name)],
            500,
            false,
            false,
        );
    }

    let cache = scan_library_dir(&tmp, None);
    println!("=== Rust Test: Found {} books ===", cache.books.len());
    for (i, b) in cache.books.iter().enumerate() {
        println!(
            "{:02}. {} — {} [Серия: {:?}] | Чтец: {} | треков={}, глав={}, обложка={}",
            i + 1,
            b.author,
            b.title,
            b.series,
            b.narrator,
            b.tracks.len(),
            b.chapters.len(),
            b.cover_path.is_some()
        );
    }

    assert_eq!(cache.books.len(), 9, "Expected 9 books, found {}", cache.books.len());

    let tulip = cache.books.iter().find(|b| b.title == "Чёрный Тюльпан").expect("Чёрный Тюльпан not found");
    assert_eq!(tulip.tracks.len(), 3);
    assert_eq!(tulip.chapters.len(), 3);
    assert_eq!(tulip.chapters[0].title, "Два брата");
    assert_eq!(tulip.chapters[1].title, "Воспитанник Яна де Витта");
    assert_eq!(tulip.chapters[2].title, "Погромщики");
    assert_eq!(tulip.author, "Александр Дюма");

    let logovo = cache.books.iter().find(|b| b.title == "Логово").expect("Логово not found");
    assert_eq!(logovo.tracks.len(), 16);
    assert_eq!(logovo.chapters.len(), 16);
    assert!(logovo.cover_path.as_ref().unwrap().ends_with("логово.jpg"));
    assert_eq!(logovo.narrator, "Олег Булдаков");
    assert!(logovo.author == "Дин КУНЦ" || logovo.author == "Кунц Дин");

    // Test incremental scan with cache
    let hot_cache = scan_library_dir(&tmp, Some(&cache));
    assert_eq!(hot_cache.books.len(), 9);
    let logovo_hot = hot_cache.books.iter().find(|b| b.title == "Логово").unwrap();
    assert_eq!(logovo_hot.tracks.len(), 16);

    let osn = cache.books.iter().find(|b| b.title == "Основание").expect("Основание not found");
    assert_eq!(osn.tracks.len(), 12);
    assert_eq!(osn.chapters.len(), 12);
    assert!(osn.cover_path.is_some());
    assert_eq!(osn.narrator, "Чтец Иванов");
    assert_eq!(osn.author, "Айзек Азимов");
    assert!(osn.tracks[0].file_name.starts_with("1_"));
    assert!(osn.tracks[11].file_name.starts_with("12_"));

    let dune = cache.books.iter().find(|b| b.title == "Дюна").expect("Дюна not found");
    assert_eq!(dune.tracks.len(), 9);
    assert_eq!(dune.narrator, "Клюквин");
    assert_eq!(dune.author, "Фрэнк Герберт");

    let sol = cache.books.iter().find(|b| b.title == "Солярис").expect("Солярис not found");
    assert_eq!(sol.author, "Станислав Лем");

    let pik = cache.books.iter().find(|b| b.title == "Пикник на обочине").expect("Пикник на обочине not found");
    assert_eq!(pik.author, "Аркадий и Борис Стругацкие");

    let witcher_books: Vec<_> = cache.books.iter().filter(|b| b.series.as_deref() == Some("Ведьмак")).collect();
    assert_eq!(witcher_books.len(), 2);
    assert_eq!(witcher_books[0].author, "Анджей Сапковский");
    assert_eq!(witcher_books[0].narrator, "Кузнецов");

    let junk_book = cache.books.iter().find(|b| b.title == "Спектакль").expect("Спектакль not found");
    assert_eq!(junk_book.chapters[0].title, "1 / 01");
    assert_eq!(junk_book.chapters[1].title, "1 / 02");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn test_russian_chapter_tags_and_filename_fallback() {
    let tmp = std::env::temp_dir().join("audiobook_rust_test_chap_tags");
    if tmp.exists() {
        let _ = fs::remove_dir_all(&tmp);
    }
    fs::create_dir_all(&tmp).unwrap();

    // Book with Russian chapter tags starting with "Глава ..." and ASCII filenames
    let b1 = tmp.join("Тест Автор - Книга с тегами");
    write_test_mp3(
        &b1.join("01_glava_01.mp3"),
        &[("TALB", "Книга с тегами"), ("TPE1", "Тест Автор"), ("TIT2", "Глава 1. Прибытие")],
        400,
        true,
        false,
    );
    write_test_mp3(
        &b1.join("02_glava_02.mp3"),
        &[("TALB", "Книга с тегами"), ("TPE1", "Тест Автор"), ("TIT2", "Глава 2. Отъезд")],
        400,
        true,
        false,
    );

    // Book with junk tags ("Track 01") and descriptive Russian filenames -> must fall back to filenames
    let b2 = tmp.join("Тест Автор - Книга без тегов");
    write_test_mp3(
        &b2.join("01 - Пролог.mp3"),
        &[("TALB", "Книга без тегов"), ("TPE1", "Тест Автор"), ("TIT2", "Track 01")],
        400,
        false,
        false,
    );
    write_test_mp3(
        &b2.join("02 - Эпилог.mp3"),
        &[("TALB", "Книга без тегов"), ("TPE1", "Тест Автор"), ("TIT2", "Track 02")],
        400,
        false,
        false,
    );

    let cache = scan_library_dir(&tmp, None);
    let tagged = cache.books.iter().find(|b| b.title == "Книга с тегами").expect("tagged book missing");
    assert_eq!(tagged.chapters.len(), 2);
    assert_eq!(tagged.chapters[0].title, "Глава 1. Прибытие");
    assert_eq!(tagged.chapters[1].title, "Глава 2. Отъезд");

    let fallback = cache.books.iter().find(|b| b.title == "Книга без тегов").expect("fallback book missing");
    assert_eq!(fallback.chapters.len(), 2);
    assert_eq!(fallback.chapters[0].title, "01 - Пролог");
    assert_eq!(fallback.chapters[1].title, "02 - Эпилог");

    let _ = fs::remove_dir_all(&tmp);
}

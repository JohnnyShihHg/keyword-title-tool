use super::tools::{downloads_for, exe_name, install_into, FFMPEG, FFPROBE, YTDLP};
use super::*;

/// 實際從網路下載這個平台的工具並執行一次。很慢（約 150MB），預設不跑：
///   KTT_TOOLS_DIR=/some/dir cargo test -p keyword-title-tool -- --ignored --nocapture
#[test]
#[ignore]
fn downloads_and_runs_tools_for_this_platform() {
    let dir = PathBuf::from(std::env::var("KTT_TOOLS_DIR").expect("set KTT_TOOLS_DIR"));
    let list = downloads_for(true, true);
    assert!(!list.is_empty(), "no downloads defined for this platform");
    install_into(&dir, &list, &|p| {
        if p.downloaded == p.total {
            println!("{} done: {} bytes", p.label, p.total);
        }
    })
    .unwrap();
    for (tool, arg) in [
        (FFMPEG, "-version"),
        (FFPROBE, "-version"),
        (YTDLP, "--version"),
    ] {
        let out = command(&dir.join(exe_name(tool)))
            .arg(arg)
            .output()
            .unwrap();
        assert!(out.status.success(), "{tool} failed to run");
        println!(
            "{tool}: {}",
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("")
        );
    }
}

mod explain_tests {
    use super::super::explain_encoder_error;

    #[test]
    fn picks_the_real_cause_not_the_shutdown_noise() {
        let stderr = "[h264_nvenc @ 000000d7bd3e3f80] The minimum required Nvidia driver for nvenc is 610.00 or newer
[vost#0:0/h264_nvenc @ 000000d7bce25d80] [enc:h264_nvenc @ 000000d7bd3d4b80] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.
[fc#0 @ 000000d7bc5dcc80] Error sending frames to consumers: Function not implemented
[vost#0:0/h264_nvenc @ 00000255d98af900] Task finished with error code: -22 (Invalid argument)
[vost#0:0/h264_nvenc @ 00000255d98af900] Terminating thread with return code -22 (Invalid argument)
[out#0/null @ 00000255d77a9680] Nothing was written into output file, because at least one of its streams received no packets.";
        let key = super::super::key_error_lines(stderr);
        assert!(
            key.starts_with("The minimum required Nvidia driver for nvenc is 610.00"),
            "{key}"
        );
        assert!(!key.contains("Task finished"));
        assert!(explain_encoder_error(&key).starts_with("NVIDIA 驅動版本太舊"));
    }

    #[test]
    fn common_errors_get_plain_hints() {
        assert!(explain_encoder_error(
            "Driver does not support the required nvenc API version. Required: 13.0 Found: 12.1"
        )
        .starts_with("NVIDIA 驅動版本太舊"));
        assert!(explain_encoder_error("Cannot load nvcuda.dll")
            .starts_with("這台電腦沒有可用的 NVIDIA"));
        assert!(explain_encoder_error(
            "Error initializing an internal MFX session: unsupported (-3)"
        )
        .starts_with("Intel 內顯"));
        assert!(explain_encoder_error("DLL amfrt64.dll failed to open")
            .starts_with("這台電腦沒有可用的 AMD"));
        assert_eq!(explain_encoder_error("something else"), "something else");
    }

    #[test]
    fn detect_flash_args_limits_scan_before_promo_tail() {
        let bounded = super::super::detect_flash_args("seg1.mp4", 150.0, Some(1611.721), true);
        assert!(bounded.windows(2).any(|w| w == ["-ss", "150.000"]));
        assert!(bounded.windows(2).any(|w| w == ["-t", "1461.721"]));
        assert!(bounded.windows(2).any(|w| w == ["-hwaccel", "auto"]));

        let unbounded = super::super::detect_flash_args("seg1.mp4", 150.0, None, false);
        assert!(!unbounded.iter().any(|a| a == "-t"));
        assert!(!unbounded.iter().any(|a| a == "-hwaccel"));
    }

    #[test]
    fn ytdlp_stale_age_check_handles_boundary_and_clock_skew() {
        use std::time::{Duration, SystemTime};
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100 * 86_400);
        let fresh = now - Duration::from_secs(59 * 86_400);
        let stale = now - Duration::from_secs(60 * 86_400);
        let future = now + Duration::from_secs(60);
        assert!(!super::super::tools::is_older_than_days(fresh, now, 60));
        assert!(super::super::tools::is_older_than_days(stale, now, 60));
        assert!(!super::super::tools::is_older_than_days(future, now, 60));
    }

    #[test]
    fn thumb_disk_cache_roundtrip_and_prune() {
        let dir = std::env::temp_dir().join(format!("ktt_thumb_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let frame1: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x11, 0xFF, 0xD9];
        let frame2: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x22, 0xFF, 0xD9];
        let mut raw = Vec::new();
        raw.extend_from_slice(&frame1);
        raw.extend_from_slice(&frame2);

        let p1 = dir.join("v1_a.mjpeg");
        super::super::save_cached_thumbs(&dir, &p1, &raw);
        let hit = super::super::load_cached_thumbs(&p1, 2).expect("cache should hit");
        assert_eq!(hit.len(), 2);
        assert!(hit.iter().all(|u| u.starts_with("data:image/jpeg;base64,")));
        // 張數不符時不沿用損毀／過期快取
        assert!(super::super::load_cached_thumbs(&p1, 3).is_none());

        // 超過上限時只保留最新的 max_files 筆
        for name in ["v1_b.mjpeg", "v1_c.mjpeg", "v1_d.mjpeg"] {
            std::fs::write(dir.join(name), &raw).unwrap();
        }
        super::super::prune_thumb_cache(&dir, 2);
        let remaining = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("mjpeg"))
            .count();
        assert_eq!(remaining, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

mod ai_tools_tests {
    use super::super::tools::{
        ai_downloads, ai_files_ready, downloads_for, extract, write_ai_markers,
    };
    use std::io::Write;
    use std::path::PathBuf;

    fn temp_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ktt_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ai_downloads_covers_expected_targets_and_paths() {
        let list = ai_downloads();
        if cfg!(windows) {
            assert_eq!(list.len(), 8);
            let mut dests: Vec<&str> = list.iter().flat_map(|d| d.dest_paths()).collect();
            dests.sort_unstable();
            assert_eq!(
                dests,
                vec![
                    "ai/ch_PP-OCRv5_det_mobile.onnx",
                    "ai/ch_PP-OCRv5_rec_mobile.onnx",
                    "ai/ch_PP-OCRv5_rec_server.onnx",
                    "ai/clip_vit_b32_vision.onnx",
                    "ai/ppocrv5_dict.txt",
                    "ai/xfeat_640x352.onnx",
                    "ort/DirectML.dll",
                    "ort/onnxruntime.dll",
                    "ort/onnxruntime_providers_shared.dll",
                ]
            );
            assert_eq!(downloads_for(true, true).len(), 3);
            let ytdlp_only: Vec<&str> = downloads_for(false, true)
                .iter()
                .flat_map(|d| d.dest_paths())
                .collect();
            assert_eq!(ytdlp_only, vec!["yt-dlp.exe", "deno.exe"]);
        } else {
            assert!(list.is_empty());
        }
    }

    #[test]
    fn extract_matches_exact_arch_suffix_and_creates_subdirs() {
        let dir = temp_test_dir("extract_arch");
        let zip_path = dir.join("multi_arch.nupkg");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            for (entry, data) in [
                (
                    "runtimes/win-arm64/native/DirectML.dll",
                    b"arm64".as_slice(),
                ),
                ("bin/x86-win/DirectML.dll", b"x86".as_slice()),
                ("bin/x64-xbox-scarlett/DirectML.dll", b"xbox".as_slice()),
                ("otherDirectML.dll", b"trap".as_slice()),
                ("bin/x64-win/DirectML.dll", b"x64-win".as_slice()),
            ] {
                zw.start_file(entry, opts).unwrap();
                zw.write_all(data).unwrap();
            }
            zw.finish().unwrap();
        }

        extract(
            &zip_path,
            &dir,
            &[("bin/x64-win/DirectML.dll", "ort/DirectML.dll")],
        )
        .unwrap();
        assert_eq!(
            std::fs::read(dir.join("ort/DirectML.dll")).unwrap(),
            b"x64-win"
        );

        let trap_zip = dir.join("suffix_boundary.zip");
        {
            let file = std::fs::File::create(&trap_zip).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("otherDirectML.dll", opts).unwrap();
            zw.write_all(b"trap").unwrap();
            zw.finish().unwrap();
        }
        assert!(extract(&trap_zip, &dir, &[("DirectML.dll", "ort/DirectML.dll")]).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ai_files_ready_requires_all_three_ort_dlls_and_all_six_ai_files() {
        let dir = temp_test_dir("ai_ready");
        assert!(!ai_files_ready(&dir));

        let ort_files = [
            "ort/onnxruntime.dll",
            "ort/onnxruntime_providers_shared.dll",
            "ort/DirectML.dll",
        ];
        let ai_files = [
            "ai/clip_vit_b32_vision.onnx",
            "ai/ch_PP-OCRv5_det_mobile.onnx",
            "ai/ch_PP-OCRv5_rec_mobile.onnx",
            "ai/ch_PP-OCRv5_rec_server.onnx",
            "ai/ppocrv5_dict.txt",
            "ai/xfeat_640x352.onnx",
        ];

        for rel in ort_files.iter().chain(ai_files[..5].iter()) {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"ok").unwrap();
        }
        assert!(!ai_files_ready(&dir));

        std::fs::write(dir.join(ai_files[5]), b"ok").unwrap();
        assert!(ai_files_ready(&dir));

        std::fs::remove_file(dir.join("ort/DirectML.dll")).unwrap();
        assert!(!ai_files_ready(&dir));

        std::fs::write(dir.join("ort/DirectML.dll"), b"ok").unwrap();
        assert!(ai_files_ready(&dir));

        write_ai_markers(&dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("ort/ort-version.txt")).unwrap(),
            "1.24.4+dml1.15.4"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("ai/ai-models-version.txt")).unwrap(),
            "ai-v1"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 實測同資料夾 promo 自動切換（設定 KTT_TOOLS_DIR 與 KTT_PROMO_DIR）。
#[test]
#[ignore]
fn resolve_promo_picks_optimal_variant_in_real_folder() {
    let tools = PathBuf::from(std::env::var("KTT_TOOLS_DIR").expect("set KTT_TOOLS_DIR"));
    let ffprobe = tools.join(exe_name(FFPROBE));
    let dir = PathBuf::from(std::env::var("KTT_PROMO_DIR").expect("set KTT_PROMO_DIR"));
    let p45_orig = dir.join("new_關鍵PROMO會員45秒.mp4").display().to_string();
    let p45_30 = dir
        .join("new_關鍵PROMO會員45秒(30FPS).mp4")
        .display()
        .to_string();
    let p20_orig = dir.join("關鍵PROMO超級留言20秒.mp4").display().to_string();
    let p20_30 = dir
        .join("關鍵PROMO超級留言20秒(30FPS).mp4")
        .display()
        .to_string();

    let jianying_sig = "h264|Main|1920x1080|yuv420p|30/1|aac|44100|2";
    let tool_sig = "h264|Main|1920x1080|yuv420p|30000/1001|aac|48000|2";

    // 1. 設定指到原版 59.94fps，放入剪映 30fps → 自動切到 (30FPS) 版
    let r45_30 =
        resolve_promo_variant(&ffprobe, None, &p45_orig, Some(jianying_sig), "30/1").unwrap();
    println!(
        "30fps input (cfg orig 45s) -> {} (switched={})",
        r45_30.path, r45_30.switched
    );
    assert_eq!(r45_30.path, p45_30);
    assert!(r45_30.switched);

    let r20_30 =
        resolve_promo_variant(&ffprobe, None, &p20_orig, Some(jianying_sig), "30/1").unwrap();
    println!(
        "30fps input (cfg orig 20s) -> {} (switched={})",
        r20_30.path, r20_30.switched
    );
    assert_eq!(r20_30.path, p20_30);
    assert!(r20_30.switched);

    // 2. 設定指到 (30FPS) 版，放入本工具 29.97fps → 自動切到 59.94fps 原版（2:1 整數倍＋48kHz）
    let r45_29 =
        resolve_promo_variant(&ffprobe, None, &p45_30, Some(tool_sig), "30000/1001").unwrap();
    println!(
        "29.97fps input (cfg 30fps 45s) -> {} (switched={})",
        r45_29.path, r45_29.switched
    );
    assert_eq!(r45_29.path, p45_orig);
    assert!(r45_29.switched);

    let r20_29 =
        resolve_promo_variant(&ffprobe, None, &p20_30, Some(tool_sig), "30000/1001").unwrap();
    println!(
        "29.97fps input (cfg 30fps 20s) -> {} (switched={})",
        r20_29.path, r20_29.switched
    );
    assert_eq!(r20_29.path, p20_orig);
    assert!(r20_29.switched);
}

/// 實測真實 ffmpeg 批次縮圖抽取＋磁碟快取命中耗時（設定 KTT_BENCH_VIDEO 與系統 PATH 上的 ffmpeg）。
#[test]
#[ignore]
fn thumbnails_batch_and_disk_cache_on_real_ffmpeg() {
    use std::time::Instant;
    let video = std::env::var("KTT_BENCH_VIDEO").expect("set KTT_BENCH_VIDEO");
    let ffmpeg = PathBuf::from("ffmpeg");
    let times = video::thumbnail_times(180.0, 12);
    let cache_dir = std::env::temp_dir().join(format!("ktt_bench_thumbs_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);

    let t0 = Instant::now();
    let (urls, raw) =
        super::extract_thumbnails_sync(&ffmpeg, &video, &times, video::TIMELINE_THUMB_HEIGHT);
    let cold_ms = t0.elapsed().as_millis();
    assert_eq!(urls.len(), 12);
    assert!(urls
        .iter()
        .all(|u| u.starts_with("data:image/jpeg;base64,")));
    let raw = raw.expect("all 12 frames should succeed and be cacheable");

    let cache_path = cache_dir.join(video::thumbnail_cache_key(
        &video,
        1,
        1,
        0.0,
        180.0,
        12,
        video::TIMELINE_THUMB_HEIGHT,
    ));
    super::save_cached_thumbs(&cache_dir, &cache_path, &raw);

    let t1 = Instant::now();
    let hit = super::load_cached_thumbs(&cache_path, 12).expect("disk cache should hit");
    let warm_us = t1.elapsed().as_micros();
    assert_eq!(hit, urls);
    println!(
        "batch cold={}ms ({} bytes, {} frames), disk cache warm={}us",
        cold_ms,
        raw.len(),
        urls.len(),
        warm_us
    );
    let _ = std::fs::remove_dir_all(&cache_dir);
}

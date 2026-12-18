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

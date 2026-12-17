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
}

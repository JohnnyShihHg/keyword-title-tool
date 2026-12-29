use super::*;

fn clip(path: &str, duration: f64) -> Clip {
    Clip {
        path: path.into(),
        duration,
        has_audio: true,
        start: None,
        end: None,
        join: Join::Flash,
        signature: Some("h264|High|1920x1080|yuv420p|30000/1001|aac|48000|2".into()),
        label: None,
        gain_db: 0.0,
    }
}

fn spec(clips: Vec<Clip>) -> RenderSpec {
    RenderSpec {
        clips,
        transition: 0.5,
        width: 1920,
        height: 1080,
        fps: "30000/1001".into(),
        encoder: Encoder::X264,
        output: "out.mp4".into(),
        force_standard: false,
    }
}

#[test]
fn plan_places_flash_and_cut_joins() {
    // 全集：第一段 ｜ promo20 ⚡ 第二段 ⚡ 第三段 ｜ promo45
    let mut clips = vec![
        clip("s1", 600.0),
        clip("p20", 20.0),
        clip("s2", 300.0),
        clip("s3", 400.0),
        clip("p45", 45.0),
    ];
    clips[1].join = Join::Cut;
    clips[4].join = Join::Cut;
    let (places, total) = plan(&spec(clips));
    let visible: Vec<f64> = places.iter().map(|p| p.visible_at).collect();
    // 閃白置中在切點：第二段的切點在 620，過場 619.75–620.25
    assert_eq!(visible, vec![0.0, 600.0, 620.25, 920.25, 1320.0]);
    assert_eq!(places[2].transition_at, Some(619.75));
    assert_eq!(places[1].transition_at, None);
    assert_eq!(total, 1365.0);
}

#[test]
fn output_duration_is_the_sum_of_clips() {
    let s = spec(vec![clip("a", 60.0), clip("b", 20.0), clip("c", 45.0)]);
    assert_eq!(output_duration(&s), 125.0);
}

#[test]
fn three_clip_graph_chains_xfade_and_acrossfade() {
    let s = spec(vec![
        clip("main.mp4", 60.0),
        clip("yt.mp4", 20.0),
        clip("promo.mp4", 45.0),
    ]);
    let args = build_render_args(&s).unwrap();
    let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
    assert!(graph.contains("[v0]tpad=stop_mode=clone:stop_duration=0.25[vt1]"));
    assert!(graph.contains("[v1]tpad=start_mode=clone:start_duration=0.25[vh1]"));
    assert!(graph.contains("[vt1][vh1]xfade=transition=fadewhite:duration=0.5:offset=59.75,fps=30000/1001,settb=AVTB[vx1]"));
    // 第二個閃白的 tpad 接的是已經整理過時間戳的 xfade 輸出（上面 [vx1] 結尾是 settb）
    assert!(graph.contains("[vx1]tpad=stop_mode=clone:stop_duration=0.25[vt2]"));
    assert!(graph.contains("[vt2][vh2]xfade=transition=fadewhite:duration=0.5:offset=79.75,fps=30000/1001,settb=AVTB[vx2]"));
    assert!(graph.contains("[a0][a1]concat=n=2:v=0:a=1[ax1]"));
    assert!(graph.contains("[ax1][a2]concat=n=2:v=0:a=1[ax2]"));
    assert!(
        !graph.contains("acrossfade"),
        "audio is not faded at a flash"
    );
    assert!(graph.contains("fps=30000/1001"));
    assert!(args.windows(2).any(|w| w == ["-map", "[vx2]"]));
    assert!(args.windows(2).any(|w| w == ["-map", "[ax2]"]));
    assert_eq!(args.last().unwrap(), "out.mp4");
    assert_eq!(args.iter().filter(|a| *a == "-i").count(), 3);
}

#[test]
fn cut_join_uses_concat_and_shifts_later_offsets() {
    // 單集：完整影片 ⚡ YT ｜ promo45
    let mut promo = clip("promo45.mp4", 45.0);
    promo.join = Join::Cut;
    let s = spec(vec![clip("main.mp4", 60.0), clip("yt.mp4", 20.0), promo]);
    let args = build_render_args(&s).unwrap();
    let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
    assert!(graph.contains("[vt1][vh1]xfade=transition=fadewhite:duration=0.5:offset=59.75,fps=30000/1001,settb=AVTB[vx1]"));
    assert!(graph.contains("[vx1][v2]concat=n=2:v=1:a=0[vx2]"));
    assert!(graph.contains("[ax1][a2]concat=n=2:v=0:a=1[ax2]"));
    assert_eq!(output_duration(&s), 125.0);
}

#[test]
fn all_cut_joins_need_no_transition_length() {
    let mut b = clip("b", 0.8);
    b.join = Join::Cut;
    let mut s = spec(vec![clip("a", 60.0), b]);
    s.transition = 0.0;
    assert!(build_render_args(&s).is_ok());
}

#[test]
fn gain_only_applies_to_marked_clips() {
    // 單集：正片 +6 ⚡ YT ｜ promo45，YT 和 promo 不加
    let mut main = clip("main.mp4", 60.0);
    main.gain_db = 6.0;
    let mut promo = clip("promo45.mp4", 45.0);
    promo.join = Join::Cut;
    let s = spec(vec![main, clip("yt.mp4", 20.0), promo]);
    let args = build_render_args(&s).unwrap();
    let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
    assert!(
        graph.contains("stereo,volume=6dB,alimiter=limit=0.95:level=false:latency=1[a0]"),
        "{graph}"
    );
    assert!(graph.contains("channel_layouts=stereo[a1]"));
    assert!(graph.contains("channel_layouts=stereo[a2]"));
    assert_eq!(graph.matches("volume=").count(), 1);
    assert!(args.windows(2).any(|w| w == ["-map", "[ax2]"]));

    // 全集：都不加就完全沒有音量濾鏡
    let s = spec(vec![clip("a", 60.0), clip("b", 20.0)]);
    assert!(!build_render_args(&s)
        .unwrap()
        .iter()
        .any(|a| a.contains("volume=")));
}

#[test]
fn trimmed_clip_seeks_input_and_uses_trimmed_length() {
    let mut yt = clip("yt.mp4", 300.0);
    yt.start = Some(30.0);
    yt.end = Some(90.0);
    let s = spec(vec![clip("main.mp4", 60.0), yt, clip("promo.mp4", 20.0)]);
    let args = build_render_args(&s).unwrap();
    let i = args.iter().position(|a| a == "yt.mp4").unwrap();
    assert_eq!(&args[i - 5..i], ["-ss", "30", "-t", "60", "-i"]);
    let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
    assert!(
        graph.contains("offset=119.75,fps=30000/1001,settb=AVTB[vx2]"),
        "{graph}"
    ); // 切點在 60 + 60，過場置中
}

#[test]
fn silent_clip_gets_generated_silence() {
    let mut promo = clip("promo.mp4", 20.0);
    promo.has_audio = false;
    let args = build_render_args(&spec(vec![clip("main.mp4", 60.0), promo])).unwrap();
    let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
    assert!(graph.contains("anullsrc=channel_layout=stereo:sample_rate=48000,atrim=0:20"));
    assert!(!graph.contains("[1:a]"));
}

#[test]
fn single_clip_is_just_normalized() {
    let args = build_render_args(&spec(vec![clip("main.mp4", 60.0)])).unwrap();
    assert!(args.windows(2).any(|w| w == ["-map", "[v0]"]));
    assert!(!args.iter().any(|a| a.contains("xfade")));
}

#[test]
fn rejects_bad_specs() {
    assert!(build_render_args(&spec(vec![])).is_err());
    assert!(build_render_args(&spec(vec![clip("a", 60.0), clip("b", 0.8)])).is_err());
    let mut s = spec(vec![clip("a", 60.0), clip("b", 20.0)]);
    s.transition = 0.0;
    assert!(build_render_args(&s).is_err());
}

#[test]
fn hardware_encoder_args() {
    let mut s = spec(vec![clip("a", 60.0), clip("b", 20.0)]);
    s.encoder = Encoder::Nvenc;
    let args = build_render_args(&s).unwrap();
    assert!(args.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
    assert!(Encoder::Qsv.probe_args().contains(&"h264_qsv".to_string()));

    s.encoder = Encoder::Qsv;
    let args = build_render_args(&s).unwrap();
    assert!(args.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));

    let mf = Encoder::Mf.probe_args();
    assert!(mf.windows(2).any(|w| w == ["-c:v", "h264_mf"]));
    assert!(mf.windows(2).any(|w| w == ["-hw_encoding", "1"]));
    assert_eq!(Encoder::HARDWARE.last(), Some(&Encoder::Mf));
}

#[test]
fn copy_mode_only_when_all_cut_untrimmed_and_identical() {
    let mut promo = clip("promo45.mp4", 45.0);
    promo.join = Join::Cut;
    let s = spec(vec![clip("main.mp4", 1800.0), promo.clone()]);
    assert!(can_copy_video(&s));

    // 有閃白（接 YT）就不行
    let s2 = spec(vec![
        clip("main.mp4", 1800.0),
        clip("yt.mp4", 60.0),
        promo.clone(),
    ]);
    assert!(!can_copy_video(&s2));

    // 規格不同就不行
    let mut other = promo.clone();
    other.signature = Some("h264|Main|1920x1080|yuv420p|30/1|aac|44100|2".into());
    assert!(!can_copy_video(&spec(vec![
        clip("main.mp4", 1800.0),
        other
    ])));

    // 不是 1080p 就不行（輸出規格要 1920×1080）
    let mut small = clip("main.mp4", 1800.0);
    small.signature = Some("h264|High|1280x720|yuv420p|30000/1001|aac|48000|2".into());
    let mut small_promo = promo.clone();
    small_promo.signature = small.signature.clone();
    assert!(!can_copy_video(&spec(vec![small, small_promo])));

    // 沒有聲音、或有裁切就不行
    let mut silent = promo.clone();
    silent.has_audio = false;
    assert!(!can_copy_video(&spec(vec![
        clip("main.mp4", 1800.0),
        silent
    ])));
    let mut trimmed = promo;
    trimmed.end = Some(10.0);
    assert!(!can_copy_video(&spec(vec![
        clip("main.mp4", 1800.0),
        trimmed
    ])));
}

#[test]
fn blockers_explain_why_copy_mode_is_off() {
    let mut promo = clip("promo45.mp4", 45.0);
    promo.join = Join::Cut;
    promo.label = Some("Promo 45 秒".into());
    promo.signature = Some("h264|High|1920x1080|yuv420p|30/1|aac|48000|2".into());
    let mut main = clip("main.mp4", 300.0);
    main.label = Some("測試3".into());
    let r = copy_blockers(&spec(vec![main.clone(), promo.clone()]));
    assert_eq!(
        r,
        vec!["「Promo 45 秒」和「測試3」規格不同：幀率 30 ≠ 29.97"]
    );

    let r = copy_blockers(&spec(vec![main.clone(), clip("yt.mp4", 60.0)]));
    assert_eq!(r, vec!["有閃白過場（閃白一定要重新編碼畫面）"]);

    promo.signature = main.signature.clone();
    assert!(copy_blockers(&spec(vec![main, promo])).is_empty());
}

#[test]
fn copy_args_and_list() {
    let mut promo = clip("C:\\promo\\it's.mp4", 45.0);
    promo.join = Join::Cut;
    let s = spec(vec![clip("C:\\video\\main.mp4", 1800.0), promo]);
    assert_eq!(
        concat_list(&s),
        "ffconcat version 1.0\nfile 'C:\\video\\main.mp4'\nfile 'C:\\promo\\it'\\''s.mp4'\n"
    );
    // 都不加音量（全集）：聲音也直接複製
    let args = build_copy_args(&s, "list.txt");
    assert!(args.windows(2).any(|w| w == ["-c:v", "copy"]));
    assert!(args.windows(2).any(|w| w == ["-c:a", "copy"]));
    assert!(!args.iter().any(|a| a.contains("volume=")));
    assert_eq!(args.iter().filter(|a| *a == "-i").count(), 1);
    assert_eq!(args.last().unwrap(), "out.mp4");
}

#[test]
fn copy_args_gain_only_marked_clips() {
    let mut main = clip("main.mp4", 1800.0);
    main.gain_db = 6.0;
    let mut promo = clip("promo45.mp4", 45.0);
    promo.join = Join::Cut;
    let args = build_copy_args(&spec(vec![main, promo]), "list.txt");
    let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
    assert_eq!(
        graph,
        "[1:a:0]volume=6dB,alimiter=limit=0.95:level=false:latency=1,apad=whole_dur=1800,atrim=end=1800[a0];\
         [2:a:0]apad=whole_dur=45,atrim=end=45[a1];[a0][a1]concat=n=2:v=0:a=1[aout]"
    );
    assert!(args.windows(2).any(|w| w == ["-map", "0:v:0"]));
    assert!(args.windows(2).any(|w| w == ["-map", "[aout]"]));
    assert!(args.windows(2).any(|w| w == ["-c:v", "copy"]));
    assert!(args.windows(2).any(|w| w == ["-c:a", "aac"]));
    assert_eq!(args.iter().filter(|a| *a == "-i").count(), 3);
}

#[test]
fn progress_lines() {
    assert_eq!(parse_progress_line("out_time_us=59500000"), Some(59.5));
    assert_eq!(parse_progress_line("out_time_ms=1000000"), Some(1.0));
    assert_eq!(parse_progress_line("out_time_us=N/A"), None);
    assert_eq!(parse_progress_line("frame=10"), None);
}

#[test]
fn probe_json() {
    let json = r#"{"streams":[
        {"codec_type":"video","codec_name":"h264","profile":"High","pix_fmt":"yuv420p","width":1920,"height":1080,"avg_frame_rate":"30000/1001","r_frame_rate":"30000/1001"},
        {"codec_type":"audio","codec_name":"aac","sample_rate":"48000","channels":2},
        {"codec_type":"video","width":600,"height":600,"disposition":{"attached_pic":1}}
    ],"format":{"duration":"1935.402000"}}"#;
    let p = parse_probe_json(json).unwrap();
    assert_eq!((p.width, p.height), (1920, 1080));
    assert!((p.fps - 29.97).abs() < 0.01);
    assert!(p.has_audio);
    assert!((p.duration - 1935.402).abs() < 1e-6);
    assert_eq!(
        p.copy_signature,
        "h264|High|1920x1080|yuv420p|30000/1001|aac|48000|2"
    );
    assert_eq!(p.has_b_frames, 0);
    assert_eq!(p.extradata_hash, "");
}

#[test]
fn probe_args_and_deep_stream_fields() {
    let args = probe_args("clip.mp4");
    assert!(args.windows(2).any(|w| w == ["-show_data_hash", "md5"]));
    assert_eq!(args.last().map(String::as_str), Some("clip.mp4"));

    let json = r#"{"streams":[
        {"codec_type":"video","codec_name":"h264","profile":"Main","pix_fmt":"yuv420p","width":1920,"height":1080,"avg_frame_rate":"30000/1001","r_frame_rate":"30000/1001","has_b_frames":2,"extradata_hash":"MD5:4b036fc8000000000000000000000000"},
        {"codec_type":"audio","codec_name":"aac","sample_rate":"48000","channels":2}
    ],"format":{"duration":"1611.0"}}"#;
    let p = parse_probe_json(json).unwrap();
    assert_eq!(p.has_b_frames, 2);
    assert_eq!(p.extradata_hash, "MD5:4b036fc8000000000000000000000000");
}

#[test]
fn probe_json_without_video_fails() {
    assert!(
        parse_probe_json(r#"{"streams":[{"codec_type":"audio"}],"format":{"duration":"3"}}"#)
            .is_err()
    );
}

#[test]
fn thumbnails_spread_evenly() {
    assert_eq!(thumbnail_times(100.0, 4), vec![12.5, 37.5, 62.5, 87.5]);
    assert!(thumbnail_times(0.0, 4).is_empty());
}

#[test]
fn timeline_thumbnail_batch_args_uses_single_process_keyframe_seek() {
    assert!(timeline_thumbnail_batch_args("clip.mp4", &[], 90).is_empty());

    // 單張時不走 concat，直接使用單張關鍵影格跳轉參數
    let one = timeline_thumbnail_batch_args("clip.mp4", &[12.5], 90);
    assert!(one.contains(&"-noaccurate_seek".to_string()));
    assert!(one.contains(&"-an".to_string()));
    assert!(!one.contains(&"-filter_complex".to_string()));
    assert!(one.windows(2).any(|w| w == ["-ss", "12.5"]));

    // 多張時合併成單一 ffmpeg 呼叫與 image2pipe MJPEG 輸出
    let many = timeline_thumbnail_batch_args("clip.mp4", &[10.0, 30.0, 50.0], 90);
    assert_eq!(many.iter().filter(|a| *a == "-i").count(), 3);
    assert_eq!(many.iter().filter(|a| *a == "-noaccurate_seek").count(), 3);
    let fc_idx = many.iter().position(|a| a == "-filter_complex").unwrap();
    let fc = &many[fc_idx + 1];
    assert!(fc
        .contains("[0:v]trim=end_frame=1,scale=-2:90:flags=fast_bilinear,setpts=PTS-STARTPTS[v0]"));
    assert!(fc
        .contains("[2:v]trim=end_frame=1,scale=-2:90:flags=fast_bilinear,setpts=PTS-STARTPTS[v2]"));
    assert!(fc.contains("[v0][v1][v2]concat=n=3:v=1:a=0[out]"));
    assert!(many.windows(2).any(|w| w == ["-fps_mode", "passthrough"]));
    assert!(many.windows(2).any(|w| w == ["-vcodec", "mjpeg"]));
    assert_eq!(many.last().unwrap(), "pipe:1");
}

#[test]
fn thumbnail_cache_key_is_deterministic_and_invalidates_on_changes() {
    let k1 = thumbnail_cache_key("C:\\clip.mp4", 1000, 500_000, 0.0, 600.0, 12, 90);
    let k2 = thumbnail_cache_key("C:\\clip.mp4", 1000, 500_000, 0.0, 600.0, 12, 90);
    assert_eq!(k1, k2);
    assert!(k1.starts_with("v1_") && k1.ends_with(".mjpeg"));

    // 檔案修改時間、大小或抽樣參數一變，快取鍵就必須不同
    assert_ne!(
        k1,
        thumbnail_cache_key("C:\\clip.mp4", 1001, 500_000, 0.0, 600.0, 12, 90)
    );
    assert_ne!(
        k1,
        thumbnail_cache_key("C:\\clip.mp4", 1000, 500_001, 0.0, 600.0, 12, 90)
    );
    assert_ne!(
        k1,
        thumbnail_cache_key("C:\\clip.mp4", 1000, 500_000, 0.0, 600.0, 8, 90)
    );
}

#[test]
fn ytdlp_lines() {
    assert!(
        matches!(parse_ytdlp_line("PROGRESS  42.3%"), Some(YtdlpLine::Progress(p)) if (p - 42.3).abs() < 1e-9)
    );
    assert!(
        matches!(parse_ytdlp_line("FILEPATH C:\\x\\abc.mp4"), Some(YtdlpLine::FilePath(p)) if p == "C:\\x\\abc.mp4")
    );
    assert!(
        matches!(parse_ytdlp_line("ID dQw4w9WgXcQ"), Some(YtdlpLine::Id(i)) if i == "dQw4w9WgXcQ")
    );
    assert!(parse_ytdlp_line("[youtube] abc: Downloading webpage").is_none());
    let args = ytdlp_args("https://youtu.be/x", "/tmp/%(id)s.%(ext)s", "/tools");
    assert!(args.contains(&"--no-simulate".to_string()));
    let format = &args[args.iter().position(|a| a == "-f").unwrap() + 1];
    assert!(
        format.starts_with("bv*[vcodec^=avc1][height<=1080]+ba[acodec^=mp4a]"),
        "{format}"
    );
    assert_eq!(args.last().unwrap(), "https://youtu.be/x");
    assert!(!args.contains(&"--js-runtimes".to_string()));

    let with_deno = ytdlp_args_with_deno(
        "https://youtu.be/x",
        "/tmp/%(id)s.%(ext)s",
        "/tools",
        Some("C:\\tools\\deno.exe"),
    );
    assert!(with_deno
        .windows(2)
        .any(|w| w == ["--js-runtimes", "deno:C:\\tools\\deno.exe"]));
}

#[test]
fn explain_ytdlp_error_surfaces_update_hint_instead_of_warning_prefix() {
    let outdated_403 = "\
WARNING: Your yt-dlp version (2026.08.19) is older than 90 days!
         It is strongly recommended to always use the latest version.
         Run \"yt-dlp --update\" or \"yt-dlp -U\" to update.
         To suppress this warning, add --no-update to your command/config.
WARNING: [youtube] No supported JavaScript runtime could be found. Only deno is enabled by default
ERROR: unable to download video data: HTTP Error 403: Forbidden";
    assert!(ytdlp_is_outdated_warning(outdated_403));
    assert!(ytdlp_needs_update(outdated_403));
    let msg = explain_ytdlp_error(outdated_403);
    assert!(
        msg.starts_with("請更新 yt-dlp（設定 → 影片工具 → 只更新 yt-dlp）："),
        "{msg}"
    );
    assert!(msg.contains("HTTP Error 403: Forbidden"), "{msg}");
    assert!(!msg.contains("WARNING:"), "{msg}");

    // 即使沒印 90 天警告，有 JS runtime 仍 403 也提醒更新 yt-dlp
    let fresh_403 = "\
WARNING: [youtube] Some other warning
ERROR: unable to download video data: HTTP Error 403: Forbidden";
    assert!(!ytdlp_is_outdated_warning(fresh_403));
    assert!(!ytdlp_missing_js_runtime(fresh_403));
    assert!(ytdlp_needs_update(fresh_403));
    assert!(explain_ytdlp_error(fresh_403).starts_with("請更新 yt-dlp"));

    // 缺少 deno（JS runtime）導致 403 時，不可誤報「yt-dlp 版本過舊」，應提示補裝 deno
    let missing_deno_403 = "\
WARNING: [youtube] No supported JavaScript runtime could be found. Only deno is enabled by default
ERROR: unable to download video data: HTTP Error 403: Forbidden";
    assert!(ytdlp_missing_js_runtime(missing_deno_403));
    assert!(!ytdlp_needs_update(missing_deno_403));
    let deno_msg = explain_ytdlp_error(missing_deno_403);
    assert!(deno_msg.starts_with("缺少 deno"), "{deno_msg}");
    assert!(deno_msg.contains("HTTP Error 403: Forbidden"), "{deno_msg}");

    // 非版本問題（例如影片已下架）只顯示真正原因，不被前面的 WARNING 蓋掉
    let unavailable = "\
WARNING: [youtube] No supported JavaScript runtime could be found.
ERROR: [youtube] abc123: Video unavailable";
    assert!(!ytdlp_needs_update(unavailable));
    assert_eq!(
        explain_ytdlp_error(unavailable),
        "YouTube 下載失敗：[youtube] abc123: Video unavailable"
    );

    // 沒有 ERROR: 行時也要略過多行縮排 WARNING
    let no_error_prefix = "\
WARNING: Your yt-dlp version (2026.08.19) is older than 90 days!
         It is strongly recommended to always use the latest version.
ssl.SSLError: certificate verify failed";
    let msg2 = explain_ytdlp_error(no_error_prefix);
    assert!(
        msg2.contains("ssl.SSLError: certificate verify failed"),
        "{msg2}"
    );
    assert!(!msg2.contains("WARNING:"), "{msg2}");
}

#[test]
fn file_names() {
    assert_eq!(
        sanitize_file_name("Intel「逆轉王牌」爆炸！？ 魏哲家嗆：食物【關鍵時刻】20261016-1張炤和"),
        "Intel「逆轉王牌」爆炸！？ 魏哲家嗆：食物【關鍵時刻】20261016-1張炤和"
    );
    assert_eq!(sanitize_file_name("a/b:c?. "), "a_b_c_");
}

#[test]
fn cut_strip_window_clamps_and_shifts_at_edges() {
    assert_eq!(cut_strip_window(100.0, 2.5, 600.0), (97.5, 5.0));
    // 靠近片頭：起點貼齊 0，仍保留完整 5 秒視窗
    assert_eq!(cut_strip_window(1.0, 2.5, 600.0), (0.0, 5.0));
    // 靠近片尾：往前移，不超出總長
    assert_eq!(cut_strip_window(599.5, 2.5, 600.0), (595.0, 5.0));
    // 影片比視窗短：取整支長度
    assert_eq!(cut_strip_window(1.5, 2.5, 3.0), (0.0, 3.0));
}

#[test]
fn cut_strip_args_use_hybrid_seek_and_mjpeg_pipe() {
    let args = cut_strip_video_args("clip.mp4", 97.5, 5.0, 29.97, 180);
    let i_pos = args.iter().position(|a| a == "-i").unwrap();
    // -i 前先粗跳 95.5，-i 後再精準跳 2
    assert_eq!(&args[i_pos - 2..i_pos], ["-ss", "95.5"]);
    assert_eq!(&args[i_pos + 2..i_pos + 4], ["-ss", "2"]);
    assert!(args.windows(2).any(|w| w == ["-vcodec", "mjpeg"]));
    assert_eq!(args.last().unwrap(), "pipe:1");

    // 起點小於 2 秒時不放前置 -ss
    let near_start = cut_strip_video_args("clip.mp4", 0.5, 4.0, 60.0, 180);
    let i_pos2 = near_start.iter().position(|a| a == "-i").unwrap();
    assert!(!near_start[..i_pos2].contains(&"-ss".to_string()));
    assert!(near_start.iter().any(|a| a.starts_with("fps=30.0000,")));
}

#[test]
fn split_jpeg_stream_handles_stuffed_bytes_and_multiple_frames() {
    // 模擬兩張含 APP0、SOS（含 FF 00 byte-stuffing）與 EOI 的 JPEG
    let frame1: Vec<u8> = vec![
        0xFF, 0xD8, // SOI
        0xFF, 0xE0, 0x00, 0x04, 0xFF, 0xD9, // APP0 內含假 EOI（應依長度跳過）
        0xFF, 0xDA, 0x00, 0x04, 0x01, 0x00, // SOS header
        0x12, 0xFF, 0x00, 0x34, // 壓縮資料（含 FF 00）
        0xFF, 0xD9, // 真 EOI
    ];
    let frame2: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0xAB, 0xFF, 0xD9];
    let mut stream = Vec::new();
    stream.extend_from_slice(&frame1);
    stream.extend_from_slice(&frame2);

    let frames = split_jpeg_stream(&stream);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0], frame1.as_slice());
    assert_eq!(frames[1], frame2.as_slice());
}

#[test]
fn audio_waveform_peaks_normalizes_buckets() {
    // 4 個 sample：0、16384（0.5）、-32768（1.0）、8192（0.25），分 2 根
    let samples: [i16; 4] = [0, 16384, -32768, 8192];
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let peaks = audio_waveform_peaks(&bytes, 2);
    assert_eq!(peaks.len(), 2);
    assert!((peaks[0] - 0.5).abs() < 1e-6);
    assert!((peaks[1] - 1.0).abs() < 1e-6);
    assert!(audio_waveform_peaks(&[], 10).is_empty());
}

#[test]
fn resolve_output_fps_auto_detects_30_and_2997() {
    let mut seg30 = clip("20261217-1.mp4", 900.0);
    seg30.signature = Some("h264|Main|1920x1080|yuv420p|30/1|aac|44100|2".into());
    let mut promo5994 = clip("promo45.mp4", 45.0);
    promo5994.signature = Some("h264|Main|1920x1080|yuv420p|60000/1001|aac|48000|2".into());
    let mut promo30 = clip("promo45_30fps.mp4", 45.0);
    promo30.signature = Some("h264|Main|1920x1080|yuv420p|30/1|aac|44100|2".into());
    let seg2997 = clip("seg1.mp4", 900.0);

    // 30fps 正片＋59.94fps promo → 自動採用 30/1
    assert_eq!(
        resolve_output_fps(&spec(vec![seg30.clone(), promo5994.clone()])),
        "30/1"
    );
    // 29.97fps 正片＋30fps promo → 正片較長，維持 30000/1001
    assert_eq!(
        resolve_output_fps(&spec(vec![seg2997.clone(), promo30])),
        "30000/1001"
    );
    // 兩者時長相等時維持預設 30000/1001
    assert_eq!(
        resolve_output_fps(&spec(vec![seg2997, seg30])),
        "30000/1001"
    );
    // 只有 59.94fps 素材時維持原 spec.fps
    assert_eq!(resolve_output_fps(&spec(vec![promo5994])), "30000/1001");
}

#[test]
fn promo_sibling_matching_strips_only_fps_tags() {
    assert_eq!(
        promo_base_stem("new_關鍵PROMO會員45秒(30FPS).mp4"),
        promo_base_stem("new_關鍵PROMO會員45秒.mp4")
    );
    assert_eq!(
        promo_base_stem("關鍵PROMO超級留言20秒(30FPS).mp4"),
        promo_base_stem("關鍵PROMO超級留言20秒.mp4")
    );
    assert!(is_promo_sibling(
        "new_關鍵PROMO會員45秒.mp4",
        "new_關鍵PROMO會員45秒(30FPS).mp4"
    ));
    assert!(is_promo_sibling(
        "new_關鍵PROMO會員45秒(30FPS).mp4",
        "new_關鍵PROMO會員45秒（29.97FPS）.mp4"
    ));
    assert!(is_promo_sibling(
        "new_關鍵PROMO會員45秒.mp4",
        "new_關鍵PROMO會員45秒_30fps.mp4"
    ));
    // 不同秒數、舊版或非影片檔不會混在一起
    assert!(!is_promo_sibling(
        "new_關鍵PROMO會員45秒.mp4",
        "關鍵PROMO超級留言20秒(30FPS).mp4"
    ));
    assert!(!is_promo_sibling(
        "new_關鍵PROMO會員45秒.mp4",
        "new_關鍵PROMO會員45秒_舊版.mp4"
    ));
    assert!(!is_promo_sibling(
        "new_關鍵PROMO會員45秒.mp4",
        "new_關鍵PROMO會員45秒(30FPS).txt"
    ));
}

#[test]
fn pick_best_promo_optimizes_for_30fps_and_2997fps_inputs() {
    let p_orig = PromoCandidate {
        path: "C:\\promo\\new_關鍵PROMO會員45秒.mp4".into(),
        signature: "h264|Main|1920x1080|yuv420p|60000/1001|aac|48000|2".into(),
    };
    let p_30 = PromoCandidate {
        path: "C:\\promo\\new_關鍵PROMO會員45秒(30FPS).mp4".into(),
        signature: "h264|Main|1920x1080|yuv420p|30/1|aac|44100|2".into(),
    };
    let p_2997 = PromoCandidate {
        path: "C:\\promo\\new_關鍵PROMO會員45秒(29.97FPS).mp4".into(),
        signature: "h264|Main|1920x1080|yuv420p|30000/1001|aac|48000|2".into(),
    };
    let two = [p_orig.clone(), p_30.clone()];
    let three = [p_orig.clone(), p_30.clone(), p_2997.clone()];

    let jianying_30_sig = "h264|Main|1920x1080|yuv420p|30/1|aac|44100|2";
    let tool_2997_sig = "h264|Main|1920x1080|yuv420p|30000/1001|aac|48000|2";

    // 輸入是剪映 30fps：就算設定選的是原版 59.94fps，仍自動改用 (30FPS) 版（規格完全吻合，可直拷）
    assert_eq!(
        pick_best_promo(&p_orig.path, &two, Some(jianying_30_sig), "30/1"),
        Some(&p_30)
    );
    // 輸入是工具 29.97fps，資料夾只有 30fps 與 59.94fps：選 59.94fps（2:1 整數倍抽格＋原生 48kHz）
    assert_eq!(
        pick_best_promo(&p_30.path, &two, Some(tool_2997_sig), "30000/1001"),
        Some(&p_orig)
    );
    // 若資料夾另有 (29.97FPS) 版：輸入 29.97fps 直接選 (29.97FPS) 版（規格完全吻合）
    assert_eq!(
        pick_best_promo(&p_30.path, &three, Some(tool_2997_sig), "30000/1001"),
        Some(&p_2997)
    );
    // 還沒放入任何主體影片時，維持使用者原本設定的檔案
    assert_eq!(pick_best_promo(&p_30.path, &two, None, ""), Some(&p_30));
    assert_eq!(pick_best_promo(&p_orig.path, &two, None, ""), Some(&p_orig));
}

#[test]
fn copy_mode_rejects_non_h264_non_yuv420p_and_non_smart_fps() {
    let mut hevc = clip("a.mp4", 60.0);
    hevc.signature = Some("hevc|Main|1920x1080|yuv420p|30000/1001|aac|48000|2".into());
    let mut hevc_b = hevc.clone();
    hevc_b.join = Join::Cut;
    assert!(!can_copy_video(&spec(vec![hevc, hevc_b])));

    let mut yuv444 = clip("a.mp4", 60.0);
    yuv444.signature = Some("h264|High|1920x1080|yuv444p|30000/1001|aac|48000|2".into());
    let mut yuv444_b = yuv444.clone();
    yuv444_b.join = Join::Cut;
    assert!(!can_copy_video(&spec(vec![yuv444, yuv444_b])));

    let mut fps60 = clip("a.mp4", 60.0);
    fps60.signature = Some("h264|Main|1920x1080|yuv420p|60000/1001|aac|48000|2".into());
    let mut fps60_b = fps60.clone();
    fps60_b.join = Join::Cut;
    assert!(!can_copy_video(&spec(vec![fps60, fps60_b])));
}

#[test]
fn build_render_args_enforces_1080p_bt709_main_bf0_and_fps() {
    let mut s = spec(vec![clip("a.mp4", 60.0)]);
    s.encoder = Encoder::Nvenc;
    let args = build_render_args(&s).unwrap();
    let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
    assert!(graph.contains("scale=1920:1080:force_original_aspect_ratio=decrease"));
    assert!(
        graph.contains("setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv")
    );
    for pair in [
        ["-c:v", "h264_nvenc"],
        ["-b:v", "12M"],
        ["-profile:v", "main"],
        ["-level:v", "4.0"],
        ["-bf", "0"],
        ["-g", "250"],
        ["-r", "30000/1001"],
        ["-colorspace", "bt709"],
        ["-color_primaries", "bt709"],
        ["-color_trc", "bt709"],
        ["-color_range", "tv"],
    ] {
        assert!(
            args.windows(2).any(|w| w == pair),
            "missing {pair:?} in {args:?}"
        );
    }

    s.encoder = Encoder::X264;
    let xargs = build_render_args(&s).unwrap();
    for pair in [
        ["-c:v", "libx264"],
        ["-profile:v", "main"],
        ["-level", "4.0"],
        ["-bf", "0"],
        ["-g", "250"],
        ["-r", "30000/1001"],
        ["-colorspace", "bt709"],
        ["-color_primaries", "bt709"],
        ["-color_trc", "bt709"],
        ["-color_range", "tv"],
    ] {
        assert!(
            xargs.windows(2).any(|w| w == pair),
            "missing {pair:?} in {xargs:?}"
        );
    }
}

#[test]
fn force_standard_requires_2997_main_48k_stereo() {
    let mut a = clip("a.mp4", 60.0);
    a.signature = Some("h264|Main|1920x1080|yuv420p|30/1|aac|44100|2".into());
    let mut b = a.clone();
    b.join = Join::Cut;
    let mut s = spec(vec![a, b]);
    assert!(can_copy_video(&s));
    assert_eq!(resolve_output_fps(&s), "30/1");

    s.force_standard = true;
    assert!(!can_copy_video(&s));
    let blockers = copy_blockers(&s);
    assert!(blockers.iter().any(|r| r.contains("29.97")), "{blockers:?}");
    assert!(blockers.iter().any(|r| r.contains("48000")), "{blockers:?}");
    assert_eq!(resolve_output_fps(&s), "30000/1001");
}

#[test]
fn copy_args_uses_copyts_when_no_gain() {
    let mut promo = clip("promo45.mp4", 45.0);
    promo.join = Join::Cut;
    let args = build_copy_args(&spec(vec![clip("main.mp4", 60.0), promo]), "list.txt");
    assert!(args.contains(&"-copyts".to_string()), "{args:?}");
}

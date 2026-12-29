use super::*;
use crate::video::Encoder;

const FD: f64 = 1001.0 / 30000.0;

fn clip(path: &str, frames: u64, join: Join) -> Clip {
    Clip {
        path: path.into(),
        duration: frames as f64 * FD + 0.005,
        has_audio: true,
        start: None,
        end: None,
        join,
        signature: None,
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
        encoder: Encoder::Nvenc,
        output: "out.mp4".into(),
        force_standard: false,
    }
}

/// 每 250 格一個關鍵格（跟各段成品一樣）
fn media(frames: u64) -> Media {
    Media {
        frames,
        keyframes: (0..frames).step_by(250).collect(),
        copyable: true,
    }
}

#[test]
fn flash_join_reencodes_only_around_the_cut() {
    // 第 1 段 → 閃白 → 第 2 段：第 1 段複製到最後一個離切點 ≥ 2 秒的關鍵格，第 2 段從第一個 ≥ 2 秒的關鍵格開始
    let s = spec(vec![
        clip("1.mp4", 1000, Join::Flash),
        clip("2.mp4", 900, Join::Flash),
    ]);
    let parts = plan(&s, &[media(1000), media(900)]).unwrap();
    assert_eq!(
        parts,
        vec![
            Part::Copy {
                clip: 0,
                from: 0,
                to: 750
            },
            Part::Run(vec![
                RunPart {
                    clip: 0,
                    from: Some(750),
                    to: None
                },
                RunPart {
                    clip: 1,
                    from: None,
                    to: Some(250)
                },
            ]),
            Part::Copy {
                clip: 1,
                from: 250,
                to: 750
            },
            Part::Run(vec![RunPart {
                clip: 1,
                from: Some(750),
                to: None
            }]),
        ]
    );
}

#[test]
fn keyframe_too_close_to_cut_is_skipped() {
    // 第 950 格離結尾只有 50 格（1.7 秒），不夠閃白加緩衝，往前用第 750 格
    let s = spec(vec![
        clip("1.mp4", 1000, Join::Flash),
        clip("2.mp4", 900, Join::Flash),
    ]);
    let mut m = media(1000);
    m.keyframes.push(950);
    let parts = plan(&s, &[m, media(900)]).unwrap();
    assert_eq!(
        parts[0],
        Part::Copy {
            clip: 0,
            from: 0,
            to: 750
        }
    );
}

#[test]
fn cut_join_copies_whole_files() {
    // 第 N 段 → 直接接 promo：兩支都整支複製，不用重編任何東西
    let s = spec(vec![
        clip("6.mp4", 1000, Join::Flash),
        clip("promo.mp4", 600, Join::Cut),
    ]);
    let parts = plan(&s, &[media(1000), media(600)]).unwrap();
    assert_eq!(
        parts,
        vec![
            Part::Copy {
                clip: 0,
                from: 0,
                to: 1000
            },
            Part::Copy {
                clip: 1,
                from: 0,
                to: 600
            },
        ]
    );
}

#[test]
fn different_spec_clip_goes_into_the_run() {
    // 全集：第 1 段 → 直接接 promo 20（30fps 原檔，不能複製）→ 閃白 → 第 2 段 … → 直接接 promo 45
    let s = spec(vec![
        clip("1.mp4", 1000, Join::Flash),
        clip("p20.mp4", 600, Join::Cut),
        clip("2.mp4", 1000, Join::Flash),
        clip("p45.mp4", 1350, Join::Cut),
    ]);
    let other = Media {
        copyable: false,
        ..media(600)
    };
    let parts = plan(
        &s,
        &[
            media(1000),
            other.clone(),
            media(1000),
            Media {
                frames: 1350,
                ..other
            },
        ],
    )
    .unwrap();
    assert_eq!(
        parts,
        vec![
            Part::Copy {
                clip: 0,
                from: 0,
                to: 1000
            },
            Part::Run(vec![
                RunPart {
                    clip: 1,
                    from: None,
                    to: None
                },
                RunPart {
                    clip: 2,
                    from: None,
                    to: Some(250)
                },
            ]),
            Part::Copy {
                clip: 2,
                from: 250,
                to: 750
            },
            Part::Run(vec![
                RunPart {
                    clip: 2,
                    from: Some(750),
                    to: None
                },
                RunPart {
                    clip: 3,
                    from: None,
                    to: None
                },
            ]),
        ]
    );
}

#[test]
fn short_clip_between_flashes_is_reencoded_whole() {
    // 中間那支太短，頭尾都要閃白、找不到可以複製的範圍：整支併進同一段重編
    let s = spec(vec![
        clip("1.mp4", 1000, Join::Flash),
        clip("short.mp4", 200, Join::Flash),
        clip("3.mp4", 1000, Join::Flash),
    ]);
    let parts = plan(&s, &[media(1000), media(200), media(1000)]).unwrap();
    assert_eq!(
        parts[1],
        Part::Run(vec![
            RunPart {
                clip: 0,
                from: Some(750),
                to: None
            },
            RunPart {
                clip: 1,
                from: None,
                to: None
            },
            RunPart {
                clip: 2,
                from: None,
                to: Some(250)
            },
        ])
    );
}

#[test]
fn nothing_copyable_falls_back() {
    let s = spec(vec![
        clip("1.mp4", 1000, Join::Flash),
        clip("2.mp4", 900, Join::Flash),
    ]);
    let no = Media {
        copyable: false,
        ..media(1000)
    };
    assert_eq!(plan(&s, &[no.clone(), Media { frames: 900, ..no }]), None);
    // 剪過開頭的素材不能直接複製（只剪結尾的改由 end_trimmed_clip_copies_body_and_reencodes_tail 驗證）
    let mut trimmed = s.clone();
    trimmed.clips[0].start = Some(1.0);
    trimmed.clips[1].start = Some(1.0);
    assert_eq!(plan(&trimmed, &[media(1000), media(900)]), None);
}

#[test]
fn run_keeps_flash_where_full_render_puts_it() {
    let s = spec(vec![
        clip("1.mp4", 1000, Join::Flash),
        clip("2.mp4", 900, Join::Flash),
    ]);
    let run = [
        RunPart {
            clip: 0,
            from: Some(750),
            to: None,
        },
        RunPart {
            clip: 1,
            from: None,
            to: Some(250),
        },
    ];
    let enc = strings(&["-c:v", "h264_nvenc"]);
    let args = run_args(&s, &run, 750.0 * FD, &enc, "run.mp4").unwrap();
    // 從第 750 格前半格開始、到第 250 格前半格結束
    let joined = args.join(" ");
    assert!(
        joined.contains(&format!("-ss {} -t", secs(749.5 * FD))),
        "{joined}"
    );
    assert!(
        joined.contains(&format!("-ss 0 -t {} -i 2.mp4", secs(249.5 * FD))),
        "{joined}"
    );
    // 整支重編時閃白在 (1000 格長 + 0.005) − 0.25 秒（寫到毫秒）；這段從第 750 格開始，往前移 750 格，寫到微秒
    let full: f64 = secs(1000.0 * FD + 0.005 - 0.25).parse().unwrap();
    assert!(
        joined.contains(&format!("offset={:.6}", full - 750.0 * FD)),
        "{joined}"
    );
    // 只出畫面
    assert!(args.contains(&"-an".to_string()));
    assert!(!joined.contains("[0:a]"));
    assert!(!joined.contains("-c:a"));
    assert_eq!(args.last().unwrap(), "run.mp4");
}

#[test]
fn full_render_args_unchanged_by_refactor() {
    // 整支重編的參數跟以前一樣有聲音
    let s = spec(vec![
        clip("1.mp4", 1000, Join::Flash),
        clip("2.mp4", 900, Join::Flash),
    ]);
    let args = video::build_render_args(&s).unwrap();
    assert!(args.contains(&"[ax1]".to_string()));
    assert!(args.windows(2).any(|w| w == ["-c:a", "aac"]));
}

#[test]
fn split_and_list_and_mux() {
    let a = split_args("C:\\x\\第2段.mp4", &[250, 750], "C:\\w\\c1_%d.mp4");
    assert!(a.windows(2).any(|w| w == ["-segment_frames", "250,750"]));
    assert!(a.windows(2).any(|w| w == ["-reset_timestamps", "1"]));
    let e = ListEntry {
        path: "a'b.mp4".into(),
        frames: 30000,
        start: 0.1,
    };
    let l = concat_list(&[e], "30000/1001");
    assert_eq!(
        l,
        "ffconcat version 1.0\nfile 'a'\\''b.mp4'\ninpoint 0.100000\nduration 1001.000000\n"
    );
    let mut s = spec(vec![
        clip("1.mp4", 1000, Join::Flash),
        clip("2.mp4", 900, Join::Flash),
    ]);
    s.clips[1].start = Some(2.0);
    let a = audio_args(&s, "a.m4a");
    let joined = a.join(" ");
    assert!(joined.contains("-i 1.mp4 -ss 2 -t"), "{joined}");
    assert!(
        joined.contains("[0:a]asetpts") && joined.contains("[1:a]asetpts"),
        "{joined}"
    );
    assert!(
        joined.contains("[a0][a1]concat=n=2:v=0:a=1[aout]"),
        "{joined}"
    );
    assert!(joined.contains("-c:a aac -b:a 192k"), "{joined}");
    let m = mux_args("list.txt", "a.m4a", "out.mp4");
    assert_eq!(
        m.join(" "),
        "-hide_banner -y -copyts -f concat -safe 0 -i list.txt -i a.m4a -map 0:v:0 -map 1:a:0 -c copy \
         -movflags +faststart -progress pipe:1 -nostats out.mp4"
    );
}

#[test]
fn lookahead_extends_run_into_copied_part() {
    let s = spec(vec![
        clip("1.mp4", 1000, Join::Flash),
        clip("2.mp4", 1000, Join::Flash),
        clip("p45.mp4", 1350, Join::Cut),
    ]);
    let other = Media {
        copyable: false,
        ..media(1350)
    };
    let parts = plan(&s, &[media(1000), media(1000), media(1350)]).unwrap();
    // 閃白小段：第 2 段開頭多做 3 秒（90 格）
    let (run, target) = with_lookahead(&s, &parts, 1);
    assert_eq!(
        run[1],
        RunPart {
            clip: 1,
            from: None,
            to: Some(250 + 90)
        }
    );
    assert_eq!(
        target,
        Some(RunTarget {
            clip: 1,
            frame: 250,
            frames: 90
        })
    );
    // 規格不同的素材後面直接接可以複製的：照原樣（直接接不會差一格）
    let parts = plan(&s, &[media(1000), other.clone(), media(1350)]).unwrap();
    let k = parts
        .iter()
        .position(|p| matches!(p, Part::Run(_)))
        .unwrap();
    let (run, target) = with_lookahead(&s, &parts, k);
    assert_eq!(
        run.last(),
        Some(&RunPart {
            clip: 1,
            from: None,
            to: None
        })
    );
    assert_eq!(target, None);
    // 最後一段後面沒東西：照原樣
    let s2 = spec(vec![
        clip("6.mp4", 1000, Join::Flash),
        clip("p45.mp4", 1350, Join::Cut),
    ]);
    let parts = plan(&s2, &[media(1000), other]).unwrap();
    let (run, target) = with_lookahead(&s2, &parts, 1);
    assert_eq!(
        run,
        vec![RunPart {
            clip: 1,
            from: None,
            to: None
        }]
    );
    assert_eq!(target, None);
}

#[test]
fn cut_found_by_frame_hashes() {
    let h = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // 試做結果：閃白……、b0 b1 b2 b3；原始素材從 b2 開始直接複製 → 小段留 5 格
    let out = h(&["w", "w", "b0", "b1", "b2", "b3", "b4"]);
    assert_eq!(find_cut(&out, &h(&["b2", "b3", "b4"])), Some(4));
    // 開頭幾格一樣（靜止畫面）：用後面第一個變化的地方定位
    let out = h(&["x", "k", "k", "k", "m", "n"]);
    assert_eq!(find_cut(&out, &h(&["k", "k", "m", "n"])), Some(2));
    // 全部一樣（黑畫面）分不出來
    assert_eq!(find_cut(&h(&["k", "k", "k", "k"]), &h(&["k", "k"])), None);
    // 對不上（濾鏡改了畫面）
    assert_eq!(find_cut(&h(&["a", "b", "c"]), &h(&["x", "y"])), None);
    let text = "#format: frame checksums
#tb 0: 1001/30000
0,          0,          0,        1,  3110400, 858aded3
";
    assert_eq!(parse_framemd5(text), vec!["858aded3".to_string()]);
}

#[test]
fn hash_dry_run_writes_framemd5_to_stdout() {
    let s = spec(vec![
        clip("1.mp4", 1000, Join::Flash),
        clip("2.mp4", 900, Join::Flash),
    ]);
    let run = [
        RunPart {
            clip: 0,
            from: Some(750),
            to: None,
        },
        RunPart {
            clip: 1,
            from: None,
            to: Some(340),
        },
    ];
    let a = run_hash_args(&s, &run, 750.0 * FD).unwrap();
    let joined = a.join(" ");
    assert!(
        joined.ends_with("-pix_fmt yuv444p -f framemd5 -an -loglevel error -"),
        "{joined}"
    );
    assert!(
        !joined.contains("movflags") && !joined.contains("progress"),
        "{joined}"
    );
    let src = source_hash_args("2.mp4", 250, 90, "30000/1001");
    assert_eq!(
        src.join(" "),
        format!(
            "-hide_banner -loglevel error -ss {} -i 2.mp4 -map 0:v:0 -frames:v 90 -pix_fmt yuv444p -f framemd5 -",
            secs(249.5 * FD)
        )
    );
}

#[test]
fn keyframes_from_packets() {
    let csv = "0,K__\n4004,___\n250250,K__\n500500,K_\n\n";
    assert_eq!(
        parse_keyframes(csv, "1/30000", "30000/1001"),
        Some(vec![0, 250, 500])
    );
    // 關鍵格不在整數格上（不是固定幀率）→ 不用聰明輸出
    assert_eq!(parse_keyframes("1500,K__\n", "1/30000", "30000/1001"), None);
    let args = keyframe_probe_args("a.mp4", 100.0);
    assert!(args
        .windows(2)
        .any(|w| w == ["-read_intervals", "%+30,70%"]));
}

#[test]
fn stream_probe_and_copyable() {
    let json = r#"{"streams":[{"codec_name":"h264","width":1920,"height":1080,"pix_fmt":"yuv420p",
        "r_frame_rate":"30000/1001","time_base":"1/30000","start_time":"0.021000","nb_frames":"48243",
        "extradata_hash":"MD5:4b03","tags":{"encoder":"Lavc61.19.101 h264_nvenc"}}]}"#;
    let info = parse_stream_probe(json).unwrap();
    assert_eq!(info.frames, 48243);
    assert_eq!(info.start, 0.021);
    assert_eq!(info.encoder, "Lavc61.19.101 h264_nvenc");
    let s = spec(vec![clip("1.mp4", 48243, Join::Flash)]);
    assert!(is_copyable(&s.clips[0], &info, &info, &s));
    let other = StreamInfo {
        extradata_hash: "MD5:ffff".into(),
        ..info.clone()
    };
    assert!(!is_copyable(&s.clips[0], &other, &info, &s));
    let p30 = StreamInfo {
        frame_rate: "30/1".into(),
        ..info.clone()
    };
    assert!(!is_copyable(&s.clips[0], &p30, &info, &s));
}

#[test]
fn audio_copy_detection_and_args() {
    let mut c1 = clip("1.mp4", 1000, Join::Flash);
    let mut c2 = clip("2.mp4", 1000, Join::Flash);
    c1.signature = Some("h264|Main|1920x1080|yuv420p|30000/1001|aac|48000|2".into());
    c2.signature = Some("h264|Main|1920x1080|yuv420p|30000/1001|aac|48000|2".into());
    let s = spec(vec![c1.clone(), c2.clone()]);
    assert!(can_copy_audio(&s));

    // 任一段有裁切、增益、或聲音規格不同就不能直接複製
    let mut trimmed = c2.clone();
    trimmed.start = Some(1.0);
    assert!(!can_copy_audio(&spec(vec![c1.clone(), trimmed])));

    let mut gained = c2.clone();
    gained.gain_db = 6.0;
    assert!(!can_copy_audio(&spec(vec![c1.clone(), gained])));

    let mut diff_sr = c2.clone();
    diff_sr.signature = Some("h264|Main|1920x1080|yuv420p|30000/1001|aac|44100|2".into());
    assert!(!can_copy_audio(&spec(vec![c1, diff_sr])));

    let args = audio_copy_args("audio.list.txt", "audio.m4a");
    assert!(args.windows(2).any(|w| w == ["-c:a", "copy"]));
    assert!(args.contains(&"-vn".to_string()));
    let mf = audio_args_with_codec(&s, "aac_mf", "audio.m4a");
    assert!(mf.windows(2).any(|w| w == ["-c:a", "aac_mf"]));
}

#[test]
fn end_trimmed_clip_copies_body_and_reencodes_tail() {
    // 模擬影片頁全集：2000 格素材只用到 1500 格（砍掉後面 500 格 promo）
    let mut c1 = clip("1.mp4", 2000, Join::Flash);
    c1.end = Some(1500.0 * FD);
    let mut c2 = clip("2.mp4", 2000, Join::Flash);
    c2.end = Some(1500.0 * FD);
    let s = spec(vec![c1, c2]);
    let kf = vec![0, 250, 500, 750, 1000, 1250, 1400, 1500, 1750];
    let media = vec![
        Media {
            frames: 2000,
            keyframes: kf.clone(),
            copyable: true,
        },
        Media {
            frames: 2000,
            keyframes: kf,
            copyable: true,
        },
    ];
    let parts = plan(&s, &media).expect("結尾裁切的素材應可直接複製前半段");
    assert_eq!(
        parts,
        vec![
            Part::Copy {
                clip: 0,
                from: 0,
                to: 1400,
            },
            Part::Run(vec![
                RunPart {
                    clip: 0,
                    from: Some(1400),
                    to: None,
                },
                RunPart {
                    clip: 1,
                    from: None,
                    to: Some(250),
                },
            ]),
            Part::Copy {
                clip: 1,
                from: 250,
                to: 1400,
            },
            Part::Run(vec![RunPart {
                clip: 1,
                from: Some(1400),
                to: None,
            }]),
        ]
    );
    // 確認開頭有裁切的素材不會直接複製
    let mut start_trimmed = clip("3.mp4", 2000, Join::Flash);
    start_trimmed.start = Some(10.0);
    let info = StreamInfo {
        codec: "h264".into(),
        profile: "Main".into(),
        level: 40,
        width: 1920,
        height: 1080,
        pix_fmt: "yuv420p".into(),
        frame_rate: "30000/1001".into(),
        time_base: "1/30000".into(),
        frames: 2000,
        duration: 0.0,
        start: 0.0,
        encoder: "Lavc61.19.101 h264_nvenc".into(),
        has_b_frames: 0,
        extradata_hash: "MD5:aaaa".into(),
        color_space: "bt709".into(),
        color_range: "tv".into(),
    };
    assert!(!is_copyable(&start_trimmed, &info, &info, &s));
    assert!(is_copyable(&s.clips[0], &info, &info, &s));

    let probe = keyframe_probe_args_for("1.mp4", 50.0, 100.0);
    assert!(probe
        .windows(2)
        .any(|w| w == ["-read_intervals", "%+30,20%+30"]));
}

#[test]
fn pick_reference_auto_detects_30fps_jianying_and_2997fps_nvenc() {
    let jianying = StreamInfo {
        codec: "h264".into(),
        profile: "Main".into(),
        level: 40,
        width: 1920,
        height: 1080,
        pix_fmt: "yuv420p".into(),
        frame_rate: "30/1".into(),
        time_base: "1/30".into(),
        frames: 27000,
        duration: 0.0,
        start: 0.0,
        encoder: String::new(),
        has_b_frames: 1,
        extradata_hash: "MD5:eb4159".into(),
        color_space: "bt709".into(),
        color_range: "tv".into(),
    };
    let nvenc_2997 = StreamInfo {
        frame_rate: "30000/1001".into(),
        time_base: "1/30000".into(),
        encoder: "Lavc61.19.101 h264_nvenc".into(),
        has_b_frames: 2,
        extradata_hash: "MD5:4b036f".into(),
        ..jianying.clone()
    };
    let promo_5994 = StreamInfo {
        frame_rate: "60000/1001".into(),
        time_base: "1/60000".into(),
        frames: 2700,
        has_b_frames: 0,
        extradata_hash: "MD5:8860db".into(),
        color_space: String::new(),
        ..jianying.clone()
    };

    // 剪映 30fps 分段＋原版 59.94fps promo：即使 spec.fps 預設 29.97，自動挑出 30/1 剪映檔為基準
    let s30 = spec(vec![
        clip("20261217-1.mp4", 27000, Join::Flash),
        clip("20261217-2.mp4", 27000, Join::Flash),
        clip("promo45.mp4", 1350, Join::Cut),
    ]);
    let (ref30, fps30) = pick_reference(
        &s30,
        &[jianying.clone(), jianying.clone(), promo_5994.clone()],
    )
    .unwrap();
    assert_eq!(fps30, SMART_FPS_30);
    assert_eq!(ref30.extradata_hash, "MD5:eb4159");
    let effective_s30 = RenderSpec {
        fps: fps30,
        ..s30.clone()
    };
    assert!(is_copyable(
        &effective_s30.clips[0],
        &jianying,
        &ref30,
        &effective_s30
    ));
    assert!(!is_copyable(
        &effective_s30.clips[2],
        &promo_5994,
        &ref30,
        &effective_s30
    ));

    // 本工具 29.97fps 分段＋(30FPS) promo：正片總時長遠大於 promo，維持 30000/1001 基準
    let s2997 = spec(vec![
        clip("seg1.mp4", 27000, Join::Flash),
        clip("promo45_30fps.mp4", 1350, Join::Cut),
    ]);
    let (ref2997, fps2997) =
        pick_reference(&s2997, &[nvenc_2997.clone(), jianying.clone()]).unwrap();
    assert_eq!(fps2997, SMART_FPS_NTSC);
    assert_eq!(ref2997.extradata_hash, "MD5:4b036f");

    // 只有 59.94fps 素材不支援聰明直拷
    let s5994 = spec(vec![clip("promo45.mp4", 1350, Join::Cut)]);
    assert_eq!(pick_reference(&s5994, &[promo_5994]), None);

    // 開頭有裁切的片段不納入基準候選
    let mut trimmed_first = s30.clone();
    trimmed_first.clips[0].start = Some(5.0);
    trimmed_first.clips[1].start = Some(5.0);
    assert_eq!(
        pick_reference(
            &trimmed_first,
            &[jianying.clone(), jianying.clone(), jianying]
        ),
        Some((
            StreamInfo {
                codec: "h264".into(),
                profile: "Main".into(),
                level: 40,
                width: 1920,
                height: 1080,
                pix_fmt: "yuv420p".into(),
                frame_rate: "30/1".into(),
                time_base: "1/30".into(),
                frames: 27000,
                duration: 0.0,
                start: 0.0,
                encoder: String::new(),
                has_b_frames: 1,
                extradata_hash: "MD5:eb4159".into(),
                color_space: "bt709".into(),
                color_range: "tv".into(),
            },
            SMART_FPS_30.into()
        ))
    );
}

#[test]
fn run_compatibility_checks_b_frames_profile_and_fps() {
    let json = r#"{"streams":[{"codec_name":"h264","profile":"Main","level":40,"width":1920,"height":1080,
        "pix_fmt":"yuv420p","color_space":"bt709","color_range":"tv","has_b_frames":1,
        "r_frame_rate":"30/1","time_base":"1/30","start_time":"0.000000","nb_frames":"1351",
        "extradata_hash":"MD5:eb4159"}]}"#;
    let reference = parse_stream_probe(json).unwrap();
    assert_eq!(reference.profile, "Main");
    assert_eq!(reference.level, 40);
    assert_eq!(reference.has_b_frames, 1);
    assert_eq!(h264_profile_flag(&reference.profile), Some("main"));
    assert_eq!(h264_level_flag(reference.level), Some("4.0".into()));
    assert!(same_fps("30/1", "30000/1000"));
    assert_eq!(canonical_smart_fps("30000/1000"), Some(SMART_FPS_30));
    assert_eq!(canonical_smart_fps("30000/1001"), Some(SMART_FPS_NTSC));
    assert_eq!(canonical_smart_fps("60000/1001"), None);

    // 外部編碼器（extradata_hash 不同）只要規格與 B-frame 深度相容即可無縫串接
    let run_ok = StreamInfo {
        frames: 300,
        extradata_hash: "MD5:different".into(),
        encoder: "Lavc61.19.101 h264_nvenc".into(),
        ..reference.clone()
    };
    assert!(is_run_compatible(&run_ok, &reference, SMART_FPS_30));

    // has_b_frames 小於參考值會在接回複製段時造成 DTS 碰撞，必須拒絕
    let run_no_bf = StreamInfo {
        has_b_frames: 0,
        ..run_ok.clone()
    };
    assert!(!is_run_compatible(&run_no_bf, &reference, SMART_FPS_30));

    // 幀率或 profile 不同不可接
    let run_wrong_fps = StreamInfo {
        frame_rate: SMART_FPS_NTSC.into(),
        ..run_ok.clone()
    };
    assert!(!is_run_compatible(&run_wrong_fps, &reference, SMART_FPS_30));

    let run_wrong_profile = StreamInfo {
        profile: "High".into(),
        ..run_ok
    };
    assert!(!is_run_compatible(
        &run_wrong_profile,
        &reference,
        SMART_FPS_30
    ));
}

#[test]
fn fast_copy_entries_requires_matching_extradata_bframes_color_and_size() {
    let mut c2 = clip("b.mp4", 600, Join::Cut);
    c2.signature = None;
    let s = spec(vec![clip("a.mp4", 1000, Join::Cut), c2]);
    let base = StreamInfo {
        codec: "h264".into(),
        profile: "Main".into(),
        level: 40,
        width: 1920,
        height: 1080,
        pix_fmt: "yuv420p".into(),
        frame_rate: "30000/1001".into(),
        time_base: "1/30000".into(),
        frames: 1000,
        duration: 0.0,
        start: 0.0,
        has_b_frames: 0,
        extradata_hash: "MD5:abc".into(),
        color_space: "bt709".into(),
        color_range: "tv".into(),
        encoder: "h264_nvenc".into(),
    };
    let ok2 = StreamInfo {
        frames: 600,
        start: 0.0,
        ..base.clone()
    };
    let (entries, fps) = fast_copy_entries(&s, &[base.clone(), ok2.clone()]).unwrap();
    assert_eq!(fps, "30000/1001");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].frames, 1000);
    assert_eq!(entries[1].frames, 600);

    // extradata_hash 不一致 → 拒絕無損直拷
    assert!(fast_copy_entries(
        &s,
        &[
            base.clone(),
            StreamInfo {
                extradata_hash: "MD5:def".into(),
                ..ok2.clone()
            }
        ]
    )
    .is_none());

    // B-frame 深度不一致 → 拒絕
    assert!(fast_copy_entries(
        &s,
        &[
            base.clone(),
            StreamInfo {
                has_b_frames: 2,
                ..ok2.clone()
            }
        ]
    )
    .is_none());

    // 色彩空間不一致 → 拒絕
    assert!(fast_copy_entries(
        &s,
        &[
            base.clone(),
            StreamInfo {
                color_space: "unknown".into(),
                ..ok2.clone()
            }
        ]
    )
    .is_none());

    // 非 1920x1080 → 拒絕
    assert!(fast_copy_entries(
        &s,
        &[
            base.clone(),
            StreamInfo {
                width: 1280,
                height: 720,
                ..ok2.clone()
            }
        ]
    )
    .is_none());

    // force_standard=true：只接受 29.97fps、Main、bf=0、bt709 tv
    let mut std_spec = s.clone();
    std_spec.force_standard = true;
    assert!(fast_copy_entries(&std_spec, &[base.clone(), ok2.clone()]).is_some());
    assert!(fast_copy_entries(
        &std_spec,
        &[
            StreamInfo {
                frame_rate: "30/1".into(),
                ..base.clone()
            },
            StreamInfo {
                frame_rate: "30/1".into(),
                ..ok2.clone()
            }
        ]
    )
    .is_none());
    assert!(fast_copy_entries(
        &std_spec,
        &[
            StreamInfo {
                has_b_frames: 1,
                ..base.clone()
            },
            StreamInfo {
                has_b_frames: 1,
                ..ok2.clone()
            }
        ]
    )
    .is_none());
    assert!(fast_copy_entries(
        &std_spec,
        &[
            StreamInfo {
                profile: "High".into(),
                ..base
            },
            StreamInfo {
                profile: "High".into(),
                ..ok2
            }
        ]
    )
    .is_none());
}

#[test]
fn parse_keyframes_with_start_handles_priming_offset() {
    // 1228-1 實測：1/30000、start=0.021、關鍵格 pts=630,250880,501130
    let csv1 = "630,K__\n250880,K__\n501130,K__\n";
    assert_eq!(parse_keyframes(csv1, "1/30000", "30000/1001"), None);
    assert_eq!(
        parse_keyframes_with_start(csv1, "1/30000", "30000/1001", 0.021),
        Some(vec![0, 250, 500])
    );

    // 1228-2+promo new 實測：1/15360、start=0.033008、關鍵格 pts=507,77307,154107
    let csv2 = "507,K__\n77307,K__\n154107,K__\n";
    assert_eq!(
        parse_keyframes(csv2, "1/15360", "30/1"),
        Some(vec![1, 151, 301])
    );
    assert_eq!(
        parse_keyframes_with_start(csv2, "1/15360", "30/1", 0.033008),
        Some(vec![0, 150, 300])
    );
}

#[test]
fn pre_normalize_threshold_and_args() {
    let mut long_clip = clip("long.mp4", 1000, Join::Cut);
    long_clip.duration = 35.0;
    let mut short_clip = clip("short.mp4", 500, Join::Cut);
    short_clip.duration = 20.0;
    assert!(should_pre_normalize(&long_clip, false));
    assert!(!should_pre_normalize(&long_clip, true));
    assert!(!should_pre_normalize(&short_clip, false));

    let s = spec(vec![long_clip.clone()]);
    let run = vec![RunPart {
        clip: 0,
        from: Some(0),
        to: Some(300),
    }];
    assert!((run_duration_secs(&s, &run, FD) - 300.0 * FD).abs() < 0.01);

    let mut trimmed = long_clip;
    trimmed.start = Some(1.0);
    trimmed.end = Some(31.0);
    let enc = strings(&[
        "-c:v",
        "h264_nvenc",
        "-colorspace",
        "bt709",
        "-color_range",
        "tv",
    ]);
    let args = normalize_clip_args(&trimmed, &s, &enc, "norm.mp4");
    assert!(args.windows(2).any(|w| w == ["-ss", "1"]));
    assert!(args.windows(2).any(|w| w == ["-t", "30"]));
    assert!(args.contains(&"-an".to_string()));
    let vf = &args[args.iter().position(|a| a == "-vf").unwrap() + 1];
    assert!(
        vf.contains("setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv")
    );
    assert!(args.ends_with(&[
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "norm.mp4".into()
    ]));

    let enc_plain = strings(&["-c:v", "libx264"]);
    let args_plain = normalize_clip_args(&short_clip, &s, &enc_plain, "plain.mp4");
    assert!(!args_plain.contains(&"-ss".to_string()));
    let vf_plain = &args_plain[args_plain.iter().position(|a| a == "-vf").unwrap() + 1];
    assert!(!vf_plain.contains("setparams="));
}

#[test]
fn fast_copy_entries_rejects_mismatched_timebase() {
    let base = StreamInfo {
        codec: "h264".into(),
        profile: "Main".into(),
        level: 40,
        width: 1920,
        height: 1080,
        pix_fmt: "yuv420p".into(),
        frame_rate: "30/1".into(),
        time_base: "1/15360".into(),
        frames: 1000,
        duration: 33.333,
        start: 0.0,
        encoder: String::new(),
        has_b_frames: 1,
        extradata_hash: "MD5:eb4159d853ec740e37fa8714be14b3f0".into(),
        color_space: "bt709".into(),
        color_range: "tv".into(),
    };
    let promo_tb30 = StreamInfo {
        time_base: "1/30".into(),
        frames: 1351,
        duration: 45.033,
        ..base.clone()
    };
    let s = spec(vec![
        clip("seg.mp4", 1000, Join::Cut),
        clip("promo45.mp4", 1351, Join::Cut),
    ]);
    assert!(
        fast_copy_entries(&s, &[base.clone(), promo_tb30]).is_none(),
        "time_base 不同（1/15360 vs 1/30）不可直接走 raw ffconcat"
    );
    let promo_same_tb = StreamInfo {
        frames: 1351,
        duration: 45.033,
        ..base.clone()
    };
    assert!(fast_copy_entries(&s, &[base, promo_same_tb]).is_some());
}

#[test]
fn canonical_timescale_and_remux_args() {
    assert_eq!(canonical_timescale("30000/1001"), Some(30000));
    assert_eq!(canonical_time_base("30000/1001"), Some("1/30000"));
    assert_eq!(canonical_timescale("30/1"), Some(15360));
    assert_eq!(canonical_time_base("30/1"), Some("1/15360"));
    assert_eq!(canonical_timescale("24/1"), None);
    assert_eq!(canonical_time_base("24/1"), None);

    let args = remux_timebase_args("promo.mp4", SMART_TIMESCALE_30, "promo_tb.mp4");
    assert!(args.windows(2).any(|w| w == ["-c", "copy"]));
    assert!(args
        .windows(2)
        .any(|w| w == ["-video_track_timescale", "15360"]));
    assert!(args.contains(&"-an".to_string()));
    assert_eq!(args.last().map(String::as_str), Some("promo_tb.mp4"));

    let parsed = parse_stream_probe(
        r#"{"streams":[{"codec_name":"h264","profile":"Main","level":40,"width":1920,"height":1080,"pix_fmt":"yuv420p","r_frame_rate":"30/1","time_base":"1/15360","nb_frames":"1351","duration":"45.033333","start_time":"0.000000","extradata_hash":"MD5:abc"}]}"#,
    )
    .unwrap();
    assert!((parsed.duration - 45.033333).abs() < 1e-6);
    assert_eq!(parsed.time_base, "1/15360");
}

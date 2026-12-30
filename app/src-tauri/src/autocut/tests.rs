use super::ai::{local_sig8, neighbour_verdict, parse_scene_priors};
use super::chain_all::clip_of;
use super::commands::{autocut_day_load, autocut_day_save};
use super::gemini;
use super::job::anchor;
use super::local_ai::{
    compare_source_lines, is_studio_by_clip, LocalAi, StillAiCache, CLIP_STUDIO_THRESHOLD,
    XFEAT_INLIERS_FALLBACK, XFEAT_INLIERS_NON_STUDIO,
};
use super::mxf_cache::{cleanup_mxf_cache, is_cached_on_disk, master_files};
use super::render::{has_dual_nvenc, overlay_crop_rgba, OverlayCrop};
use super::replan::{master_final_settled, master_tail_nonprogram, should_check_all};
use super::smart::{probe_stream, smart_render};
use super::stills_share::{on_network, stills_add_files};
use super::watcher::{
    clock_of, filter_ai_cache_from, is_output_name, since_clock, still_recording_error, wait_stable,
};
use super::{AutocutConfig, PlanSeg, Render, RenderJob, Shared, TitlesSource, MASTER_SETTLE};
use keyword_title_core::autocut::stills::StillSet;
use keyword_title_core::autocut::{image, plan, secs, FrameInfo, Layout, FPS, H, W};
use keyword_title_core::video::{Encoder, Join, RenderSpec};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod day_file_tests {
    use super::*;

    #[test]
    fn day_settings_round_trip_and_reject_odd_names() {
        let dir = std::env::temp_dir().join(format!("kwt-day-{}", std::process::id()));
        let d = dir.to_str().unwrap().to_string();
        let s = |x: &str| x.to_string();
        assert_eq!(
            autocut_day_load(d.clone(), s("20261120"), s("acMasks")).unwrap(),
            None
        );
        autocut_day_save(d.clone(), s("20261120"), s("acMasks"), s(r#"{"1":[]}"#)).unwrap();
        autocut_day_save(d.clone(), s("20261120"), s("acMasks"), s(r#"{"2":[]}"#)).unwrap();
        assert_eq!(
            autocut_day_load(d.clone(), s("20261120"), s("acMasks"))
                .unwrap()
                .as_deref(),
            Some(r#"{"2":[]}"#)
        );
        assert!(dir.join(".autocut").join("acMasks-20261120.json").is_file());
        assert!(!dir
            .join(".autocut")
            .join("acMasks-20261120.json.tmp")
            .exists());
        for (date, kind) in [
            ("today", "acMasks"),
            ("2026112", "acMasks"),
            ("20261120", "../x"),
            ("20261120", ""),
        ] {
            assert!(
                autocut_day_save(d.clone(), s(date), s(kind), s("{}")).is_err(),
                "{date} {kind}"
            );
        }
        assert!(autocut_day_save(s(" "), s("20261120"), s("acMasks"), s("{}")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

mod unit_tests {
    use super::*;

    #[test]
    fn since_accepts_minutes_or_seconds() {
        let (len, shift) = (17_984usize, 17_623usize);
        let a = vec![
            (PathBuf::from(r"\\srv\ch03\b.mp4"), 0.0, secs(len)),
            (PathBuf::from(r"\\srv\ch03\c.mp4"), secs(len), secs(len)),
        ];
        let b = vec![
            (PathBuf::from(r"\\srv\ch03\a.mp4"), 0.0, secs(shift)),
            (PathBuf::from(r"\\srv\ch03\b.mp4"), secs(shift), secs(len)),
            (
                PathBuf::from(r"\\srv\ch03\c.mp4"),
                secs(shift + len),
                secs(len),
            ),
        ];
        for f in [0usize, 1234, len - 1, len, len + 77, 2 * len - 5] {
            assert_eq!(anchor(&a, f), anchor(&b, f + shift), "frame {f}");
        }
        assert_eq!(anchor(&a, 1234), "b.mp4@1234");
        assert_eq!(
            since_clock(Some("21:50")),
            Some((21 * 3600 + 50 * 60, false))
        );
        assert_eq!(
            since_clock(Some("2150")),
            Some((21 * 3600 + 50 * 60, false))
        );
        assert_eq!(
            since_clock(Some("21:55:40")),
            Some((21 * 3600 + 55 * 60 + 40, true))
        );
        assert_eq!(
            since_clock(Some("21：55：40")),
            Some((21 * 3600 + 55 * 60 + 40, true))
        );
        assert_eq!(since_clock(Some("")), None);
        assert_eq!(since_clock(Some("9:5")), None);
        assert_eq!(since_clock(None), None);
        assert_eq!(clock_of("20261109215113"), Some(21 * 3600 + 51 * 60 + 13));
    }

    #[test]
    fn network_paths() {
        assert!(on_network(Path::new(r"\\server\yt上傳\1028關鍵\替換畫面")));
        assert!(on_network(Path::new(r"\\?\UNC\server\share")));
        assert!(!on_network(Path::new(r"\\?\C:\Users\user\Downloads")));
        assert!(!on_network(Path::new("/tmp/stills")));
    }

    #[test]
    fn adding_stills_moves_local_files() {
        let tmp = std::env::temp_dir().join(format!("ktt-move-{}", std::process::id()));
        let (dl, stills) = (tmp.join("下載"), tmp.join("靜圖"));
        std::fs::create_dir_all(&dl).unwrap();
        std::fs::create_dir_all(&stills).unwrap();
        std::fs::write(dl.join("靜幀導出01.jpg"), b"x").unwrap();
        let out = stills_add_files(
            stills.display().to_string(),
            3,
            vec![dl.join("靜幀導出01.jpg").display().to_string()],
        )
        .unwrap();
        assert_eq!(out.len(), 1);
        assert!(Path::new(&out[0]).is_file());
        assert!(!dl.join("靜幀導出01.jpg").exists(), "下載資料夾不留原檔");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn output_names_are_not_recordings() {
        assert!(is_output_name("第1段.mp4"));
        assert!(is_output_name("全集.mp4"));
        assert!(!is_output_name("第一段.mp4"));
        assert!(!is_output_name("1022-1NEW.mp4"));
    }

    /// 12/11：-2、-3 先寫完，-1 晚 3 分鐘才寫完。母帶不照順序匯出，每個都要等大小穩定
    #[test]
    fn masters_wait_until_written_whatever_the_order() {
        let mxf = Path::new(r"\\server\share\關鍵22\CM22OK-1211-4968-1.MXF");
        let mp4 = Path::new(r"\\server\share\2026_12_11\錄影_20261211215000.mp4");
        assert!(wait_stable(false, mxf), "母帶排前面也要等");
        assert!(wait_stable(true, mxf));
        assert!(!wait_stable(false, mp4), "側錄前面的檔一定錄完了");
        assert!(wait_stable(true, mp4));
    }

    #[test]
    fn master_files_of_the_day_across_folders() {
        let root = std::env::temp_dir().join(format!("ktt-master-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (dir, name) in [
            ("關鍵22", "CM22OK-1210-4967-2.MXF"),
            ("關鍵22", "CM22OK-1210-4967-1.MXF"),
            ("關鍵22", "CM22OK-1209-4960-1.MXF"),
            ("關鍵22", "notes.txt"),
            ("關鍵23/1210", "CM23OK-1210-4971-02.MXF"),
            ("關鍵23/1210", "CM23OK-1210-4971-01.MXF"),
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join(name), b"x").unwrap();
        }
        let names = |d: &Path, date: &str| -> Vec<String> {
            master_files(d, date).into_iter().map(|f| f.0).collect()
        };
        assert_eq!(
            names(&root, "1210"),
            [
                "CM22OK-1210-4967-1.MXF",
                "CM22OK-1210-4967-2.MXF",
                "CM23OK-1210-4971-01.MXF",
                "CM23OK-1210-4971-02.MXF"
            ]
        );
        assert_eq!(names(&root.join("關鍵23"), "1210").len(), 2);
        assert!(names(&root, "1211").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn master_files_prefers_revised_suffix_over_base() {
        let root = std::env::temp_dir().join(format!("ktt-master-rev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for name in [
            "CM22OK-1218-4973-01.MXF",
            "CM22OK-1218-4973-01N.MXF",
            "CM22OK-1218-4973-02.MXF",
            "CM22OK-1218-4973-02NEW.MXF",
            "CM22OK-1218-4973-03.MXF",
            "CM22OK-1218-4973-04.MXF",
            "CM22OK-1218-4973-04_2.MXF",
            "CM23OK-1218-4973-1.MXF",
            "CM23OK-1218-4973-10.MXF",
        ] {
            std::fs::write(root.join(name), b"x").unwrap();
        }
        let got: Vec<String> = master_files(&root, "1218")
            .into_iter()
            .map(|f| f.0)
            .collect();
        assert_eq!(
            got,
            [
                "CM22OK-1218-4973-01N.MXF",
                "CM22OK-1218-4973-02NEW.MXF",
                "CM22OK-1218-4973-03.MXF",
                "CM22OK-1218-4973-04.MXF",
                "CM22OK-1218-4973-04_2.MXF",
                "CM23OK-1218-4973-1.MXF",
                "CM23OK-1218-4973-10.MXF",
            ]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn master_final_settled_waits_for_unscanned_or_recent_masters() {
        let m03 = "CM23OK-1210-4971-03.MXF";
        let m04 = "CM23OK-1210-4971-04.MXF";
        let old = Some(MASTER_SETTLE);
        let young = Some(MASTER_SETTLE - Duration::from_secs(1));

        // 只有 -03：還沒滿 MASTER_SETTLE 要繼續等；滿了才能結算
        assert!(!master_final_settled(&[(m03, young)], &[m03], false));
        assert!(master_final_settled(&[(m03, old)], &[m03], false));

        // -03 與 -04 都在資料夾：只掃到 -03 時不可結算；都掃到且都超過 MASTER_SETTLE 才結算
        assert!(!master_final_settled(
            &[(m03, old), (m04, old)],
            &[m03],
            false
        ));
        assert!(!master_final_settled(
            &[(m03, old), (m04, young)],
            &[m03, m04],
            false
        ));
        assert!(master_final_settled(
            &[(m03, old), (m04, old)],
            &[m03, m04],
            false
        ));
        assert!(!master_final_settled(&[(m03, None)], &[m03], false));
    }

    #[test]
    fn master_final_settled_bypasses_age_in_batch_mode() {
        let m03 = "CM23OK-1210-4971-03.MXF";
        let m04 = "CM23OK-1210-4971-04.MXF";
        // 整批模式不用等 MASTER_SETTLE，但仍要資料夾裡所有母帶都掃完（防 12/10 只掃到 03 就出半段）
        assert!(!master_final_settled(
            &[(m03, None), (m04, None)],
            &[m03],
            true
        ));
        assert!(master_final_settled(
            &[(m03, None), (m04, Some(Duration::from_secs(1)))],
            &[m03, m04],
            true
        ));
    }

    #[test]
    fn master_tail_nonprogram_requires_5s_nonprogram_tail() {
        let need = (5.0 * FPS) as usize;
        let frame = |program: bool| FrameInfo {
            program,
            layout: Layout::Full,
            luma: 100.0,
            cut_diff: 0.0,
            tmpl: -1,
            iou: 0.0,
            label_lines: 0,
            sims: Vec::new(),
        };

        // 片尾不足 5 秒 → 不算結束
        let short = vec![frame(false); need - 1];
        assert!(!master_tail_nonprogram(&short, 0));

        // 剛滿 5 秒非節目 → 算結束
        let ok = vec![frame(false); need];
        assert!(master_tail_nonprogram(&ok, 0));

        // 5 秒裡大部分還是節目畫面（低於 EDGE_NONPROGRAM）→ 不算結束
        let mut mixed = vec![frame(false); need];
        for f in mixed.iter_mut().take(need / 2) {
            f.program = true;
        }
        assert!(!master_tail_nonprogram(&mixed, 0));

        // 只允許極少數雜訊格符合 EDGE_NONPROGRAM（例如最後 5 秒內有 1 格誤判為 program）
        let mut almost = vec![frame(false); need];
        almost[0].program = true;
        assert_eq!(
            master_tail_nonprogram(&almost, 0),
            (need - 1) as f32 >= need as f32 * plan::EDGE_NONPROGRAM
        );
    }

    #[test]
    fn manual_mask_does_not_reuse_neighbour_studio_answer() {
        let ours = "參考「穿著粉色洋裝的女子在堆滿包裝貨物的倉庫中展示 B300 機頭」、讀到 「政論節目畫面播出女子在倉庫展示貨物的影片」（看得到本節目的攝影棚，不接）";
        assert_eq!(neighbour_verdict(false, ours), None);
        assert_eq!(
            neighbour_verdict(true, "同一場").map(|v| v.0),
            Some(Some(true))
        );
    }

    #[test]
    fn unfinished_recording_is_not_a_scan_error() {
        let err = "掃描失敗：[mov,mp4,m4a,3gp,3g2,mj2 @ 000001e0d3e60940] moov atom not found\n\
                   [in#0 @ 000001e0d3e610c0] Error opening input: Invalid data found when processing input\n\
                   Error opening input file \\\\server\\share\\split001.mp4.";
        assert!(still_recording_error(err));
        assert!(still_recording_error(
            "掃描失敗：Error opening input file \\\\server\\share\\CM22OK-1218-4973-01N.MXF: Permission denied"
        ));
        assert!(still_recording_error(
            "掃描失敗：Invalid data found when processing input"
        ));
        assert!(!still_recording_error(
            "掃描失敗：No such file or directory"
        ));
    }

    #[test]
    fn titles_source_json() {
        let c: AutocutConfig = serde_json::from_str(
            r#"{"watch_dir":"a","output_dir":"b","titles":{"kind":"Sync","value":"20261022"}}"#,
        )
        .unwrap();
        assert!(matches!(c.titles, TitlesSource::Sync(ref d) if d == "20261022"));
        assert!(c.auto_render && c.make_all && c.only.is_none());
    }

    #[test]
    fn dual_nvenc_detection_distinguishes_p5000_and_p2000() {
        assert!(has_dual_nvenc("NVIDIA Quadro P5000"));
        assert!(has_dual_nvenc("NVIDIA GeForce RTX 4090"));
        assert!(!has_dual_nvenc("NVIDIA Quadro P2000"));
        assert!(!has_dual_nvenc("NVIDIA GeForce GTX 1060 6GB"));
    }

    #[test]
    fn overlay_crop_finds_even_aligned_bbox() {
        let empty = image::RgbaImage::new(100, 60);
        assert_eq!(overlay_crop_rgba(&empty), OverlayCrop::Empty);

        let mut img = image::RgbaImage::new(100, 60);
        img.put_pixel(11, 7, image::Rgba([255, 0, 0, 255]));
        img.put_pixel(25, 19, image::Rgba([255, 0, 0, 128]));
        assert_eq!(overlay_crop_rgba(&img), OverlayCrop::Rect(10, 6, 16, 14));

        let full = image::RgbaImage::from_pixel(100, 60, image::Rgba([0, 0, 0, 255]));
        assert_eq!(overlay_crop_rgba(&full), OverlayCrop::Full);
    }

    #[test]
    fn mxf_cache_cleanup_removes_old_day_and_part_files() {
        let root = std::env::temp_dir().join(format!("ktt-mxf-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("CM22OK-1215-01.MXF"), b"today").unwrap();
        std::fs::write(root.join("CM22OK-1215-01.MXF.meta"), b"5").unwrap();
        std::fs::write(root.join("CM22OK-1214-01.MXF"), b"old").unwrap();
        std::fs::write(root.join("CM22OK-1215-02.MXF.part"), b"half").unwrap();

        assert!(is_cached_on_disk(&root, "CM22OK-1215-01.MXF", 5));
        assert!(!is_cached_on_disk(&root, "CM22OK-1215-01.MXF", 99));

        cleanup_mxf_cache(&root, "1215");
        assert!(root.join("CM22OK-1215-01.MXF").is_file());
        assert!(root.join("CM22OK-1215-01.MXF.meta").is_file());
        assert!(!root.join("CM22OK-1214-01.MXF").exists());
        assert!(!root.join("CM22OK-1215-02.MXF.part").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ai_retry_delay_handles_503_429_and_retry_after() {
        assert_eq!(
            gemini::retry_delay(503, 0, None),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            gemini::retry_delay(503, 1, None),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            gemini::retry_delay(503, 2, None),
            Some(Duration::from_secs(20))
        );
        assert_eq!(gemini::retry_delay(503, 3, None), None);
        assert_eq!(
            gemini::retry_delay(503, 0, Some("12")),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            gemini::retry_delay(503, 0, Some("999")),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            gemini::retry_delay(429, 0, None),
            Some(Duration::from_secs(20))
        );
        assert_eq!(
            gemini::retry_delay(500, 0, None),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            gemini::retry_delay(502, 0, None),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            gemini::retry_delay(504, 0, None),
            Some(Duration::from_secs(5))
        );
        assert_eq!(gemini::retry_delay(400, 0, None), None);
        assert_eq!(gemini::retry_delay(403, 0, None), None);
        assert!(gemini::is_transient_error(
            "Gemini 回應 503：This model is currently experiencing high demand."
        ));
        assert!(gemini::is_transient_error("Gemini 回應 429：quota"));
        assert!(!gemini::is_transient_error("Gemini 回應 400：bad request"));
        assert!(!gemini::is_transient_error("已停止"));
    }

    /// 12/18 重開監看時 6 段皆已命中 `.done`（`to_send` 為空），但 `全集.mp4` 還是舊版：
    /// 必須主動觸發 `CheckAll` 檢查全集；若有段未完整、指紋不符或本輪已送出單段任務則不重複送。
    #[test]
    fn replan_triggers_check_all_only_when_all_segments_already_done() {
        let mk_seg = |n: usize, fp: Option<&str>| PlanSeg {
            n,
            state: "完整",
            rec_start: Some(0.0),
            rec_end: Some(60.0),
            recorded: 60.0,
            masks: 0,
            job: fp.map(|f| RenderJob {
                n,
                pieces: vec![(0, 1800)],
                masks: Vec::new(),
                bars: Vec::new(),
                files: Vec::new(),
                out: PathBuf::from(format!("第{n}段.mp4")),
                work: PathBuf::from(".autocut"),
                gain_db: 0.0,
                watermarks: Vec::new(),
                fingerprint: f.into(),
            }),
            bars: Vec::new(),
            manual: Vec::new(),
        };
        let done = |fp: &str| Render::Done {
            output: "out.mp4".into(),
            fingerprint: fp.into(),
        };

        let segs = vec![mk_seg(1, Some("fp1")), mk_seg(2, Some("fp2"))];
        let mut renders = HashMap::new();
        renders.insert(1, done("fp1"));
        renders.insert(2, done("fp2"));

        assert!(should_check_all(&segs, &renders, true));
        assert!(!should_check_all(&segs, &renders, false));
        assert!(!should_check_all(&[], &renders, true));

        // 任一段指紋不符（例如關閉自動出片、舊成品未重出）→ 不送 CheckAll
        renders.insert(2, done("fp2-old"));
        assert!(!should_check_all(&segs, &renders, true));

        // 任一段未完整（job 為 None）→ 不送 CheckAll
        let incomplete = vec![mk_seg(1, Some("fp1")), mk_seg(2, None)];
        renders.insert(2, done("fp2"));
        assert!(!should_check_all(&incomplete, &renders, true));
    }
}

mod smart_render_tests {
    use super::*;

    /// 拿真的各段成品合成全集（只重編閃白附近），跟整支重編的全集比對用。很慢、要有素材，預設不跑：
    ///   KTT_SMART_DIR=<有第1段…第6段.mp4 的資料夾> KTT_PROMO20=… KTT_PROMO45=… KTT_TOOLS_DIR=<ffmpeg 資料夾>
    ///   KTT_SMART_OUT=<輸出檔> cargo test -p keyword-title-tool smart_render_real -- --ignored --nocapture
    #[test]
    #[ignore]
    fn smart_render_real_full_episode() {
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let dir = PathBuf::from(env("KTT_SMART_DIR"));
        let tools = PathBuf::from(env("KTT_TOOLS_DIR"));
        let (ffmpeg, ffprobe) = (tools.join("ffmpeg.exe"), tools.join("ffprobe.exe"));
        let out = env("KTT_SMART_OUT");
        let mut clips = Vec::new();
        for n in 1..=6 {
            let p = dir.join(format!("第{n}段.mp4")).display().to_string();
            clips.push(
                clip_of(&ffprobe, &p, &format!("第 {n} 段"), Join::Flash, None, None).unwrap(),
            );
            if n == 1 {
                let p20 = env("KTT_PROMO20");
                clips.push(clip_of(&ffprobe, &p20, "Promo 20 秒", Join::Cut, None, None).unwrap());
            }
        }
        let p45 = env("KTT_PROMO45");
        clips.push(clip_of(&ffprobe, &p45, "Promo 45 秒", Join::Cut, None, None).unwrap());
        let spec = RenderSpec {
            clips,
            transition: 0.5,
            width: W,
            height: H,
            fps: "30000/1001".into(),
            encoder: Encoder::Nvenc,
            output: out.clone(),
            force_standard: false,
        };
        let work = PathBuf::from(&out).with_extension("smart");
        let shared = Shared::default();
        let t = Instant::now();
        let r = smart_render(
            &|m| println!("{m}"),
            &shared,
            (&ffmpeg, &ffprobe),
            &spec,
            &work,
            false,
            &mut |_| {},
        );
        let _ = std::fs::remove_dir_all(&work);
        println!("smart_render: {r:?} in {:.1}s", t.elapsed().as_secs_f64());
        assert_eq!(r, Ok(true));
        // 12/08：畫面整條晚了 21 毫秒（清單第一個檔的聲音前置被當成起點）
        let got = probe_stream(&ffprobe, &out).unwrap();
        assert_eq!(got.start, 0.0, "畫面要從 0 開始");
    }

    /// 模擬影片頁全集：吃 6 支已串接成品（每支皆結尾裁切砍片尾／閃白切點）＋ Promo 20/45，驗證聰明直拷正確性與速度。
    ///   KTT_TRIM_CLIPS="1.mp4=1610.7|2.mp4=1075.6|..." KTT_PROMO20=... KTT_PROMO45=... KTT_TOOLS_DIR=... KTT_SMART_OUT=...
    #[test]
    #[ignore]
    fn smart_render_real_trimmed_full_episode() {
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let tools = PathBuf::from(env("KTT_TOOLS_DIR"));
        let (ffmpeg, ffprobe) = (tools.join("ffmpeg.exe"), tools.join("ffprobe.exe"));
        let out = env("KTT_SMART_OUT");
        let mut clips = Vec::new();
        for (idx, item) in env("KTT_TRIM_CLIPS").split('|').enumerate() {
            let (p, end_s) = item.split_once('=').expect("path=end_secs");
            let end: f64 = end_s.parse().expect("end secs");
            clips.push(
                clip_of(
                    &ffprobe,
                    p,
                    &format!("第 {} 段", idx + 1),
                    Join::Flash,
                    None,
                    Some(end),
                )
                .unwrap(),
            );
            if idx == 0 {
                let p20 = env("KTT_PROMO20");
                clips.push(clip_of(&ffprobe, &p20, "Promo 20 秒", Join::Cut, None, None).unwrap());
            }
        }
        let p45 = env("KTT_PROMO45");
        clips.push(clip_of(&ffprobe, &p45, "Promo 45 秒", Join::Cut, None, None).unwrap());
        let spec = RenderSpec {
            clips,
            transition: 0.5,
            width: W,
            height: H,
            fps: "30000/1001".into(),
            encoder: Encoder::Nvenc,
            output: out.clone(),
            force_standard: false,
        };
        let work = PathBuf::from(&out).with_extension("smart");
        let shared = Shared::default();
        let t = Instant::now();
        let r = smart_render(
            &|m| println!("{m}"),
            &shared,
            (&ffmpeg, &ffprobe),
            &spec,
            &work,
            false,
            &mut |_| {},
        );
        let _ = std::fs::remove_dir_all(&work);
        println!(
            "smart_render_trimmed: {r:?} in {:.1}s",
            t.elapsed().as_secs_f64()
        );
        assert_eq!(r, Ok(true));
        let got = probe_stream(&ffprobe, &out).unwrap();
        assert_eq!(got.start, 0.0, "畫面要從 0 開始");
    }
}

mod local_ai_integration_tests {
    use super::*;
    use crate::autocut::ai;

    fn synthetic_rgb(w: u32, h: u32, seed: u8) -> image::RgbImage {
        image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([
                ((x.wrapping_mul(7) + y.wrapping_mul(13) + seed as u32) % 256) as u8,
                ((x.wrapping_mul(11) ^ y.wrapping_mul(3) ^ seed as u32) % 256) as u8,
                ((x + y * 5 + seed as u32 * 17) % 256) as u8,
            ])
        })
    }

    #[test]
    fn local_sig8_tracks_involved_stills_and_ignores_unrelated() {
        let dir = std::env::temp_dir().join(format!("kwt-sig8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p_a = dir.join("a.png");
        let p_b = dir.join("b.png");
        let img_a = synthetic_rgb(64, 36, 1);
        let img_b1 = synthetic_rgb(64, 36, 2);
        img_a.save(&p_a).unwrap();
        img_b1.save(&p_b).unwrap();

        let set1 = StillSet::build(vec![
            ("a.png".into(), p_a.display().to_string(), img_a.clone()),
            ("b.png".into(), p_b.display().to_string(), img_b1),
        ]);
        let idx_a = set1.stills.iter().position(|s| s.name == "a.png").unwrap();
        let idx_b = set1.stills.iter().position(|s| s.name == "b.png").unwrap();

        let sig = set1.signature();
        let sig8_a1 = local_sig8(&sig, &set1, &[idx_a]);
        let sig8_b1 = local_sig8(&sig, &set1, &[idx_b]);
        assert_eq!(sig8_a1.len(), 8);
        assert!(sig8_a1.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(sig8_a1, sig8_b1);
        assert_ne!(sig8_a1, local_sig8("other-sig", &set1, &[idx_a]));

        // 修改 b.png 的大小與內容，a.png 不變 → 只引用 a.png 的 sig8 必須完全不變，引用 b.png 的必須失效
        let img_b2 = synthetic_rgb(128, 72, 99);
        img_b2.save(&p_b).unwrap();
        let set2 = StillSet::build(vec![
            ("a.png".into(), p_a.display().to_string(), img_a),
            ("b.png".into(), p_b.display().to_string(), img_b2),
        ]);
        let idx_a2 = set2.stills.iter().position(|s| s.name == "a.png").unwrap();
        let idx_b2 = set2.stills.iter().position(|s| s.name == "b.png").unwrap();

        assert_eq!(
            local_sig8(&sig, &set2, &[idx_a2]),
            sig8_a1,
            "未改動的靜圖 a.png 之快取簽章應維持不變"
        );
        assert_ne!(
            local_sig8(&sig, &set2, &[idx_b2]),
            sig8_b1,
            "被替換的靜圖 b.png 之快取簽章應自動改變"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ai_tsv_stores_legacy_and_local_v1_keys_side_by_side() {
        let dir = std::env::temp_dir().join(format!("kwt-aitsv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tsv = dir.join("ai.tsv");

        let rows = [
            ("100|200|Scene|Full|a.jpg|ours2", true, "Gemini：外部"),
            ("300|400|Gap|Dual|b.jpg", false, "Gemini：不同"),
            (
                "local_v1|deadbeef|500|600|Scene|Full|a.jpg|ours2",
                false,
                "本機 CLIP：本節目攝影棚",
            ),
            (
                "local_v1|deadbeef|700|800|Shot|Dual|a.jpg",
                true,
                "本機 AI：外部素材（來源字／特徵符合）",
            ),
        ];
        for &(k, same, note) in &rows {
            gemini::append_cache(&tsv, k, same, note);
        }
        let loaded = gemini::load_cache(&tsv);
        assert_eq!(loaded.len(), rows.len());
        for &(k, same, note) in &rows {
            assert_eq!(loaded.get(k), Some(&(same, note.to_string())), "key {k}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_ai_thresholds_and_derived_file_layout() {
        assert!((CLIP_STUDIO_THRESHOLD - 0.840).abs() < 1e-6);
        assert_eq!(XFEAT_INLIERS_NON_STUDIO, 18);
        assert_eq!(XFEAT_INLIERS_FALLBACK, 47);

        let mut anchor = [0f32; 512];
        anchor[0] = 1.0;
        let mut at_edge = [0f32; 512];
        at_edge[0] = CLIP_STUDIO_THRESHOLD;
        at_edge[1] = (1.0 - CLIP_STUDIO_THRESHOLD * CLIP_STUDIO_THRESHOLD).sqrt();
        assert!(is_studio_by_clip(&at_edge, &[anchor]).is_some());

        let mut below = [0f32; 512];
        below[0] = CLIP_STUDIO_THRESHOLD - 0.002;
        below[1] = (1.0 - below[0] * below[0]).sqrt();
        assert!(is_studio_by_clip(&below, &[anchor]).is_none());

        // 滿版圖自動衍生的「小框」版本：layout=Dual，但檔案本身版型 file_layout() 必須是 Full（供 2B/2C 裁切）
        let full_img = synthetic_rgb(160, 90, 7);
        let set = StillSet::build(vec![("full.png".into(), "/s/full.png".into(), full_img)]);
        let orig = set.stills.iter().find(|s| !s.derived()).unwrap();
        let derived = set.stills.iter().find(|s| s.from_full).unwrap();
        assert_eq!(orig.layout, Layout::Full);
        assert_eq!(orig.file_layout(), Layout::Full);
        assert_eq!(derived.layout, Layout::Dual);
        assert_eq!(derived.file_layout(), Layout::Full);

        // 行數不一致（無雙行具體配對時），整串需達 OCR_MISMATCH_FULL_MIN (0.85) 才判同來源
        assert_eq!(
            compare_source_lines(
                &["翻攝微博".into(), "非洲草原獅群".into()],
                &["翻攝微博非洲草原獅群".into()],
            ),
            Some(true)
        );
        assert_eq!(
            compare_source_lines(
                &["翻攝微博".into(), "完全不同的主題".into()],
                &["翻攝微博非洲草原獅群".into()],
            ),
            None
        );
    }

    #[test]
    fn filter_ai_cache_from_drops_local_and_legacy_entries_at_or_after_offset() {
        let mut cache = HashMap::from([
            (
                "100|200|Scene|Full|a.jpg|ours2".into(),
                (false, "legacy-keep".into()),
            ),
            (
                "500|600|Gap|Full|a.jpg".into(),
                (true, "legacy-drop".into()),
            ),
            (
                "local_v1|deadbeef|300|450|Scene|Full|a.jpg|ours2".into(),
                (false, "local-keep".into()),
            ),
            (
                "local_v1|deadbeef|500|650|Scene|Full|a.jpg|ours2".into(),
                (true, "local-drop-exact".into()),
            ),
            (
                "local_v1|deadbeef|900|990|Shot|Dual|a.jpg".into(),
                (true, "local-drop-after".into()),
            ),
        ]);

        assert!(filter_ai_cache_from(&mut cache, 500));
        assert_eq!(cache.len(), 2);
        assert!(cache.contains_key("100|200|Scene|Full|a.jpg|ours2"));
        assert!(cache.contains_key("local_v1|deadbeef|300|450|Scene|Full|a.jpg|ours2"));
        assert!(!filter_ai_cache_from(&mut cache, 500));
    }

    #[test]
    fn parse_scene_priors_validates_sig8_and_legacy_keys() {
        let dir = std::env::temp_dir().join(format!("kwt-priors-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p_a = dir.join("a.png");
        let img_a = synthetic_rgb(64, 36, 5);
        img_a.save(&p_a).unwrap();

        let set = StillSet::build(vec![("a.png".into(), p_a.display().to_string(), img_a)]);
        let idx_a = set.stills.iter().position(|s| s.name == "a.png").unwrap();
        let sig = set.signature();
        let valid_sig8 = local_sig8(&sig, &set, &[idx_a]);

        let cache = HashMap::from([
            (
                "100|200|Scene|Full|a.png|ours2".into(),
                (true, "legacy-ok".into()),
            ),
            (
                format!("local_v1|{valid_sig8}|300|400|Scene|Full|a.png|ours2"),
                (false, "local-valid".into()),
            ),
            (
                "local_v1|00000000|500|600|Scene|Full|a.png|ours2".into(),
                (true, "local-stale-sig8".into()),
            ),
            (
                format!("local_v1|{valid_sig8}|700|800|Scene|Full|missing.png|ours2"),
                (true, "local-missing-still".into()),
            ),
            (
                format!("local_v1|{valid_sig8}|850|900|Gap|Full|a.png"),
                (true, "non-scene".into()),
            ),
        ]);

        let mut priors = parse_scene_priors(&cache, &sig, &set);
        priors.sort_by_key(|p| p.0);
        assert_eq!(
            priors,
            vec![
                (100, 200, "Full".to_string(), true, "legacy-ok".to_string()),
                (
                    300,
                    400,
                    "Full".to_string(),
                    false,
                    "local-valid".to_string()
                ),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_ai_missing_models_and_staged_smoke_safeguards() {
        // 風險 4（缺裝）：空資料夾必須回傳 None，絕不 panic（沙盒下亦可執行）
        let empty = std::env::temp_dir().join(format!("kwt-empty-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&empty);
        std::fs::create_dir_all(&empty).unwrap();
        assert!(LocalAi::try_load(&empty).is_none());
        let _ = std::fs::remove_dir_all(&empty);
    }

    /// 實機 staged DirectML/CPU + 風險 3/4 冒煙測試（需先 staged `%LOCALAPPDATA%\tw.ebc.keyword-title-tool\tools\` 並於無沙盒環境執行）：
    ///   cargo test -p keyword-title-tool local_ai_staged_real_models_smoke -- --ignored --nocapture
    #[test]
    #[ignore]
    fn local_ai_staged_real_models_smoke() {
        let local_app = std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA must be set");
        let staged = PathBuf::from(local_app)
            .join("tw.ebc.keyword-title-tool")
            .join("tools");
        let ai = LocalAi::try_load(&staged).expect("staged tools 應能正常載入 LocalAi");
        assert!(
            matches!(ai.backend_label(), "DirectML" | "CPU"),
            "unexpected backend: {}",
            ai.backend_label()
        );
        println!("LocalAi backend: {}", ai.backend_label());

        // Stage 2A：CLIP 向量必須有限值且 L2 正規化為 1.0
        let whole = synthetic_rgb(768, 432, 11);
        let embs = ai.embed_clip(&[whole]).expect("embed_clip");
        assert_eq!(embs.len(), 1);
        let norm: f32 = embs[0].iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!(
            embs[0].iter().all(|v| v.is_finite()) && (norm - 1.0).abs() < 1e-3,
            "unexpected norm {norm}"
        );

        // Stage 2B：全黑 1080p 畫面（Full / Dual）不得產生任何幻覺文字
        let black = image::RgbImage::new(W, H);
        assert!(ai
            .ocr_source_roi(&black, Layout::Full)
            .expect("ocr Full")
            .is_empty());
        assert!(ai
            .ocr_source_roi(&black, Layout::Dual)
            .expect("ocr Dual")
            .is_empty());

        // Stage 2C：1080p 紋理畫面在 Full / Dual 皆可提取 XFeat 特徵
        let textured = synthetic_rgb(W, H, 23);
        let _ = ai
            .extract_xfeat(&textured, Layout::Full)
            .expect("xfeat Full");
        let _ = ai
            .extract_xfeat(&textured, Layout::Dual)
            .expect("xfeat Dual");

        // 風險 3（靜圖變動清除記憶體快取）：刪除原檔後先驗證快取命中，clear() 後再驗證重新讀檔失敗
        let still_dir =
            std::env::temp_dir().join(format!("kwt-still-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&still_dir);
        std::fs::create_dir_all(&still_dir).unwrap();
        let still_path = still_dir.join("sample.png");
        black.save(&still_path).unwrap();
        let p_str = still_path.display().to_string();

        let mut cache = StillAiCache::default();
        assert!(cache
            .get_or_extract_ocr(&ai, &p_str, Layout::Full)
            .unwrap()
            .is_empty());
        let _ = cache
            .get_or_extract_xfeat(&ai, &p_str, Layout::Full)
            .unwrap();
        std::fs::remove_file(&still_path).unwrap();
        assert!(cache.get_or_extract_ocr(&ai, &p_str, Layout::Full).is_ok());
        assert!(cache
            .get_or_extract_xfeat(&ai, &p_str, Layout::Full)
            .is_ok());
        cache.clear();
        assert!(cache.get_or_extract_ocr(&ai, &p_str, Layout::Full).is_err());
        assert!(cache
            .get_or_extract_xfeat(&ai, &p_str, Layout::Full)
            .is_err());
        let _ = std::fs::remove_dir_all(&still_dir);

        // 風險 4（僅有 ORT DLL、缺少 .onnx 模型）：try_load 退回 CPU 且各階段回傳 Err，不 panic
        let ort_only = std::env::temp_dir().join(format!("kwt-ort-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ort_only);
        std::fs::create_dir_all(ort_only.join("ort")).unwrap();
        std::fs::create_dir_all(ort_only.join("ai")).unwrap();
        for dll in ["onnxruntime.dll", "onnxruntime_providers_shared.dll"] {
            let src = staged.join("ort").join(dll);
            if src.is_file() {
                std::fs::copy(src, ort_only.join("ort").join(dll)).unwrap();
            }
        }
        let degraded = LocalAi::try_load(&ort_only).expect("僅缺模型檔時 try_load 應仍回傳 Some");
        assert_eq!(degraded.backend_label(), "CPU");
        assert!(degraded.embed_clip(&[synthetic_rgb(768, 432, 1)]).is_err());
        assert!(degraded.ocr_source_roi(&black, Layout::Full).is_err());
        assert!(degraded.extract_xfeat(&textured, Layout::Full).is_err());
        let _ = std::fs::remove_dir_all(&ort_only);
    }

    #[test]
    fn manual_external_still_resolves_without_stills_dir_and_caches_layout() {
        use super::super::replan::{resolve_manual_still_indices, same_path};
        use keyword_title_core::autocut::stills::StillSet;

        let dir = std::env::temp_dir().join(format!("kwt-ext-manual-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let img_path = dir.join("ext_gpt01.png");
        let img = image::RgbImage::from_pixel(320, 180, image::Rgb([40, 80, 120]));
        img.save(&img_path).unwrap();
        let path_str = img_path.display().to_string();

        let mut stills = StillSet::default();
        let mut cache = HashMap::new();
        let ids = resolve_manual_still_indices(&mut stills, &mut cache, &path_str)
            .expect("外部圖片應能直接掛進手動遮罩清單");
        assert_eq!(ids.len(), 2);
        assert_eq!(stills.stills[ids[0]].name, "ext_gpt01.png");
        assert_eq!(stills.stills[ids[0]].layout, Layout::Full);
        assert_eq!(stills.stills[ids[1]].layout, Layout::Dual);
        assert_eq!(cache.len(), 1);

        // 同一路徑（含斜線不同）再次查詢會直接命中已掛入的項目，不重複新增
        let alt_slash = path_str.replace('\\', "/");
        assert!(same_path(&path_str, &alt_slash));
        let ids2 = resolve_manual_still_indices(&mut stills, &mut cache, &alt_slash).unwrap();
        assert_eq!(ids2, ids);
        assert_eq!(stills.stills.len(), 2);

        // 不存在的檔案要回傳 Err（呼叫端不可退回亂挑別的靜圖）
        let missing = dir.join("not_found.jpg").display().to_string();
        assert!(resolve_manual_still_indices(&mut stills, &mut cache, &missing).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_wake_and_pending_renders_roundtrip() {
        let shared = Shared::default();
        assert!(!shared.take_wake());
        assert!(!shared.has_pending_renders());

        shared.notify_wake();
        assert!(shared.take_wake());
        assert!(!shared.take_wake(), "take_wake 應一次消費完畢");

        shared.pending_renders.lock().unwrap().insert(1);
        shared.pending_renders.lock().unwrap().insert(3);
        assert!(shared.has_pending_renders());
        let drained = shared.take_pending_renders();
        assert!(drained.contains(&1) && drained.contains(&3) && drained.len() == 2);
        assert!(!shared.has_pending_renders());
    }

    #[test]
    fn shared_retry_skip_and_mxf_cache_evict() {
        use super::super::mxf_cache::{is_cached_on_disk, MxfCache};

        let shared = std::sync::Arc::new(Shared::default());
        shared
            .retry_files
            .lock()
            .unwrap()
            .insert("CM23OK-1223-4980-1.MXF".into());
        let retried = shared.take_retry_files();
        assert!(retried.contains("CM23OK-1223-4980-1.MXF"));
        assert!(shared.take_retry_files().is_empty());

        shared
            .skipped_files
            .lock()
            .unwrap()
            .insert("CM23OK-1223-4980-1.MXF".into());
        assert!(shared
            .skipped_files_snapshot()
            .contains("CM23OK-1223-4980-1.MXF"));

        // MxfCache::evict 會把已落盤的本地快取檔與 .meta 一併清掉，避免重掃讀回壞檔
        let dir = std::env::temp_dir().join(format!("kwt-mxf-evict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = MxfCache::new(&dir, "1223", shared);
        let cache_dir = dir.join("mxf_cache");
        let name = "CM23OK-1223-4980-1.MXF";
        std::fs::write(cache_dir.join(name), b"123456").unwrap();
        std::fs::write(cache_dir.join(format!("{name}.meta")), "6").unwrap();
        assert!(is_cached_on_disk(&cache_dir, name, 6));

        cache.evict(name);
        assert!(!is_cached_on_disk(&cache_dir, name, 6));
        assert!(!cache_dir.join(name).exists());
        assert!(!cache_dir.join(format!("{name}.meta")).exists());

        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ai_channel_override_still_anchor_and_sanitized_cfg() {
        use super::super::render::anchor_to_seg_frame;
        use super::super::replan::{build_sanitized_rerender_cfg, resolve_override_still};
        use super::super::watcher::overrides_stamp;

        let mut stills = StillSet::build(vec![(
            "cuba02.jpg".into(),
            r"C:\stills\cuba02.jpg".into(),
            image::RgbImage::from_pixel(W, H, image::Rgb([80, 80, 80])),
        )]);
        let mut cache = HashMap::new();
        let (idx_full, lay_full) =
            resolve_override_still(&mut stills, &mut cache, "cuba02.jpg", Some(Layout::Full))
                .unwrap();
        assert_eq!(lay_full, Layout::Full);
        assert_eq!(idx_full, 0);
        let (_, lay_dual) =
            resolve_override_still(&mut stills, &mut cache, "CUBA02.JPG", Some(Layout::Dual))
                .unwrap();
        assert_eq!(lay_dual, Layout::Dual);
        assert!(resolve_override_still(&mut stills, &mut cache, "missing.jpg", None).is_err());

        let files = vec![
            (PathBuf::from(r"C:\rec\A.MXF"), 0.0, secs(1000)),
            (PathBuf::from(r"C:\rec\B.MXF"), secs(1000), secs(1000)),
        ];
        let pieces = vec![(100, 500), (1100, 1400)];
        assert_eq!(anchor_to_seg_frame("A.MXF@100", &files, &pieces), Some(0));
        assert_eq!(anchor_to_seg_frame("A.MXF@500", &files, &pieces), Some(400));
        assert_eq!(anchor_to_seg_frame("B.MXF@150", &files, &pieces), Some(450));
        assert_eq!(anchor_to_seg_frame("A.MXF@700", &files, &pieces), None);

        let cfg = AutocutConfig {
            watch_dir: r"C:\watch".into(),
            stills_dir: r"C:\stills".into(),
            output_dir: r"C:\out".into(),
            titles: TitlesSource::Text("第一段\n標題".into()),
            auto_render: false,
            make_all: true,
            since: None,
            end_cutoff: None,
            rotate_secs: Some(5.0),
            only: Some(vec![1]),
            gt: None,
            batch: false,
            ai_key: Some("SECRET-KEY".into()),
            ai_key_file: Some(r"C:\secret\key.txt".into()),
            ai_model: Some("gemini".into()),
            gain_db: 6.0,
            watermarks: vec![],
            promo_20: String::new(),
            promo_45: String::new(),
            transition: 0.5,
            encoder: None,
            date_tag: "1228".into(),
            chains: HashMap::new(),
            bars: HashMap::new(),
            manual_masks: HashMap::new(),
        };
        let sanitized = build_sanitized_rerender_cfg(
            &cfg,
            Some(Path::new(r"C:\out\.autocut\rerender_titles.txt")),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
        assert!(sanitized.ai_key.is_none());
        assert!(sanitized.ai_key_file.is_none());
        assert!(sanitized.batch);
        assert!(sanitized.auto_render);
        assert!(sanitized.only.is_none());
        assert!(matches!(sanitized.titles, TitlesSource::File(_)));

        let tmp = std::env::temp_dir().join(format!("kwt-ov-stamp-{}", std::process::id()));
        assert!(overrides_stamp(&tmp).is_none());
        std::fs::write(&tmp, "{}").unwrap();
        assert!(overrides_stamp(&tmp).is_some());
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn ocr_majority_verdict_blocks_single_hit_with_empty_samples() {
        // 12/28 第 4 段 M10/M11：3 格只有 1 格 OCR 符合、其餘 2 格無字/棚內 → 不可放行整段
        assert_eq!(
            ai::ocr_majority_verdict(3, 1, 0, false, Some("翻攝抖音 / 福建泉州跨年"), None, "ok"),
            None
        );
        // 3 格中有 2 格符合且無衝突 → 可放行
        assert_eq!(
            ai::ocr_majority_verdict(3, 2, 0, false, Some("翻攝抖音 / 福建泉州跨年"), None, "ok"),
            Some((true, "ok「翻攝抖音 / 福建泉州跨年」".into()))
        );
        // 有任何衝突 → 不放行
        assert_eq!(
            ai::ocr_majority_verdict(3, 2, 1, true, Some("翻攝抖音 / 福建泉州跨年"), None, "ok"),
            None
        );
        // 衝突過半 → 明確判不遮
        assert_eq!(
            ai::ocr_majority_verdict(3, 0, 2, true, None, Some("翻攝網路 / 中國各地跨年"), "ok"),
            Some((
                false,
                "本機 OCR：不同來源「翻攝網路 / 中國各地跨年」".into()
            ))
        );
    }

    #[test]
    fn gemini_generic_ref_and_prompt_guardrails() {
        assert!(ai::is_generic_gemini_ref(""));
        assert!(ai::is_generic_gemini_ref("翻攝 X"));
        assert!(ai::is_generic_gemini_ref("翻攝 網路"));
        assert!(ai::is_generic_gemini_ref("翻攝 抖音"));
        assert!(!ai::is_generic_gemini_ref("翻攝 抖音 / 福建泉州跨年"));
        assert!(!ai::is_generic_gemini_ref("翻攝 X\n伊朗國產汽車品質差"));

        let p_box = gemini::compare_box_prompt(1, 3);
        assert!(!p_box.contains("右上角的來源標示不同沒關係"));
        assert!(p_box.contains("不確定就回 same: false"));
        assert!(p_box.contains("同一支外部影片"));

        let p_scene_studio = gemini::compare_scene_prompt(1, 3, true);
        let p_scene_plain = gemini::compare_scene_prompt(1, 3, false);
        assert!(p_scene_studio.contains("同一支翻攝影片"));
        assert!(p_scene_studio.contains("不確定就回 same: false"));
        assert!(p_scene_plain.contains("同一支翻攝影片"));
        assert!(p_scene_plain.contains("不確定就回 same: false"));

        let p_label = gemini::compare_label_prompt(1, 3);
        assert!(p_label.contains("單行通用平台字樣"));
    }

    #[test]
    fn filter_ai_cache_from_handles_local_v2() {
        let mut cache = HashMap::from([
            (
                "local_v2|deadbeef|100|200|Scene|Full|a.jpg|ours2".into(),
                (false, "keep".into()),
            ),
            (
                "local_v2|deadbeef|500|600|Gap|Full|a.jpg".into(),
                (true, "drop".into()),
            ),
        ]);
        assert!(filter_ai_cache_from(&mut cache, 500));
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key("local_v2|deadbeef|100|200|Scene|Full|a.jpg|ours2"));
    }

    #[test]
    fn audit_sheets_args_and_tag_drawing() {
        let a = vec!["ktt.exe".into(), "--audit-sheets".into()];
        let parsed = crate::autocut::parse_audit_sheets_args(&a).unwrap();
        assert!(parsed.output_dir.is_none());
        assert!(!parsed.verify);

        let b = vec![
            "ktt.exe".into(),
            "--audit-sheets".into(),
            r"D:\out".into(),
            "--verify".into(),
        ];
        let parsed_b = crate::autocut::parse_audit_sheets_args(&b).unwrap();
        assert_eq!(parsed_b.output_dir, Some(PathBuf::from(r"D:\out")));
        assert!(parsed_b.verify);

        // --overview 與 --zoom 參數解析與時間格式支援
        let ov_args = vec![
            "ktt.exe".into(),
            "--audit-sheets".into(),
            r"D:\out".into(),
            "--overview".into(),
            "1,4".into(),
            "--step".into(),
            "2.5".into(),
            "--rendered".into(),
        ];
        let parsed_ov = crate::autocut::parse_audit_sheets_args(&ov_args).unwrap();
        assert!(parsed_ov.parse_error.is_none());
        assert_eq!(
            parsed_ov.mode,
            crate::autocut::audit_sheets::AuditSheetsMode::Overview {
                segments: vec![1, 4]
            }
        );
        assert_eq!(parsed_ov.step_sec, Some(2.5));
        assert!(parsed_ov.rendered);

        let zm_args = vec![
            "ktt.exe".into(),
            "--audit-sheets".into(),
            "--zoom".into(),
            "5".into(),
            "01:05.5".into(),
            "75.25".into(),
            r"D:\out".into(),
        ];
        let parsed_zm = crate::autocut::parse_audit_sheets_args(&zm_args).unwrap();
        assert!(parsed_zm.parse_error.is_none());
        assert_eq!(parsed_zm.output_dir, Some(PathBuf::from(r"D:\out")));
        assert_eq!(
            parsed_zm.mode,
            crate::autocut::audit_sheets::AuditSheetsMode::Zoom {
                segment: 5,
                start_sec: 65.5,
                end_sec: 75.25
            }
        );
        let nle = crate::autocut::audit_sheets::parse_audit_time_sec("00;01;00;15").unwrap();
        assert!((nle - (60.0 + 15.0 / FPS)).abs() < 1e-4);

        // replace 模式區間差集計算：原本 3 段自動遮罩，replace 只留中間 1 段 add → 自動挑出被清掉的 2 段驗收
        let diff = crate::autocut::audit_sheets::subtract_sec_intervals(
            &[(10.0, 20.0), (50.0, 60.0), (100.0, 120.0)],
            &[(50.0, 60.0)],
        );
        assert_eq!(diff, vec![(10.0, 20.0), (100.0, 120.0)]);

        let mut img = image::RgbImage::new(200, 40);
        crate::autocut::audit_sheets::draw_tag(
            &mut img,
            4,
            4,
            "M01 | S4 [MASK]",
            image::Rgb([255, 224, 64]),
        );
        assert!(img.pixels().any(|p| p[0] == 255 && p[1] == 224));

        // 缺少 audit.json 時應回 Err 並留下 error.txt
        let dir = std::env::temp_dir().join(format!("kwt-asheets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let err = crate::autocut::run_audit_sheets(crate::autocut::audit_sheets::AuditSheetsArgs {
            output_dir: Some(dir.clone()),
            verify: false,
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.contains("audit.json"), "{err}");
        assert!(dir
            .join(".autocut")
            .join("audit_sheets")
            .join("error.txt")
            .is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transparent_cutout_png_auto_resolves_to_overlay_even_if_dual_hinted() {
        use super::super::replan::{resolve_manual_still_indices, resolve_override_still};
        use keyword_title_core::autocut::{BAND, BOX};

        let dir = std::env::temp_dir().join(format!("kwt-alpha-ov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let card_path = dir.join("關鍵遮版(小).png");
        let mut rgba = image::RgbaImage::from_pixel(W, H, image::Rgba([0, 0, 0, 0]));
        for y in BOX.1..BAND.0 {
            for x in BOX.0..BOX.2 {
                rgba.put_pixel(x, y, image::Rgba([15, 35, 95, 255]));
            }
        }
        rgba.save(&card_path).unwrap();
        let card_str = card_path.display().to_string();

        let mut stills = StillSet::default();
        let mut cache = HashMap::new();

        // 就算呼叫端傳 Layout::Dual 或 None，透明小框公版圖卡都必須回傳 Layout::Overlay（原位透明疊加，不裁切壓縮）
        let (_, lay_dual_hint) =
            resolve_override_still(&mut stills, &mut cache, &card_str, Some(Layout::Dual)).unwrap();
        assert_eq!(lay_dual_hint, Layout::Overlay);

        let (_, lay_auto) =
            resolve_override_still(&mut stills, &mut cache, &card_str, None).unwrap();
        assert_eq!(lay_auto, Layout::Overlay);

        let manual_ids = resolve_manual_still_indices(&mut stills, &mut cache, &card_str).unwrap();
        assert_eq!(manual_ids.len(), 1);
        assert_eq!(stills.stills[manual_ids[0]].layout, Layout::Overlay);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

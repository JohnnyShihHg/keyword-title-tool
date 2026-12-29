use super::*;
use crate::autocut::frame::Mask;
use crate::autocut::stills::{Still, StillSet, Template};
use crate::autocut::titles::parse_titles;
use crate::autocut::{FrameInfo, Layout, END_TRIM, FPS, SIM_NCC};
use image::GrayImage;
use std::collections::BTreeMap;

fn frame(program: bool) -> FrameInfo {
    FrameInfo {
        program,
        layout: Layout::Full,
        luma: 100.0,
        cut_diff: 0.0,
        tmpl: -1,
        iou: 0.0,
        label_lines: 0,
        sims: vec![],
    }
}

/// 一張靜圖、一個樣板的最小集合
fn one_still_set() -> StillSet {
    let mask = Mask::from_fn(4, 4, |_, _| 0.0);
    StillSet {
        stills: vec![Still {
            name: "s.jpg".into(),
            path: "/s.jpg".into(),
            segment: None,
            layout: Layout::Full,
            template: Some(0),
            source: StillSet::build(vec![(
                "x.jpg".into(),
                "/x.jpg".into(),
                image::RgbImage::new(crate::autocut::W, crate::autocut::H),
            )])
            .stills[0]
                .source
                .clone(),
            small: GrayImage::new(80, 45),
            content_x: None,
            non_1080p: false,
            from_full: false,
            from_box: false,
        }],
        templates: vec![Template {
            layout: Layout::Full,
            mask,
            stills: vec![0],
            generic: false,
            split: None,
        }],
        off: Vec::new(),
        kin: Vec::new(),
    }
}

#[test]
fn stills_of_other_segments_are_ignored() {
    // 10/27：第 2 段 iPhone 的靜圖（翻攝 X）蓋到第 3 段普吉島淹水。放進「第2段」子資料夾後第 3 段完全不比
    let mut set = one_still_set();
    set.stills[0].segment = Some(2);
    let mut f = frame(true);
    f.tmpl = 0;
    f.iou = 0.95;
    // 來源字一樣、畫面只有幾分像（別的素材剛好同一個來源）
    f.sims = vec![0.7];
    let n = 6 * FPS as usize;
    let frames: Vec<FrameInfo> = (0..n).map(|_| f.clone()).collect();
    let seg = |g: usize| Segment {
        n: g,
        pieces: vec![(0, n)],
        start_ok: true,
        end_ok: true,
    };
    assert_eq!(
        segment_masks(&frames, &set, &seg(2)).len(),
        1,
        "自己這段照樣遮"
    );
    assert!(
        segment_masks(&frames, &set, &seg(3)).is_empty(),
        "別段的靜圖不遮"
    );
    assert!(reused_segments(&frames, &set, &seg(3)).is_empty());
    // 11/06 第 4 段重播第 1 段的 60 Minutes：畫面幾乎一樣＋同一個來源字 → 第 1 段的靜圖第 4 段也拿來比
    let replay: Vec<FrameInfo> = frames
        .iter()
        .map(|f| FrameInfo {
            sims: vec![0.95],
            ..f.clone()
        })
        .collect();
    assert_eq!(
        reused_segments(&replay, &set, &seg(3))
            .iter()
            .map(|r| r.0)
            .collect::<Vec<_>>(),
        vec![2]
    );
    assert_eq!(
        segment_masks(&replay, &set, &seg(3)).len(),
        1,
        "重播的素材要遮"
    );
    // 只有半秒像：不算重播
    let blip: Vec<FrameInfo> = (0..n)
        .map(|i| {
            if i < FPS as usize / 2 {
                replay[i].clone()
            } else {
                frames[i].clone()
            }
        })
        .collect();
    assert!(reused_segments(&blip, &set, &seg(3)).is_empty());
    set.stills[0].segment = None;
    assert_eq!(
        segment_masks(&frames, &set, &seg(3)).len(),
        1,
        "共用的每段都比"
    );
}

#[test]
fn runs_fills_gaps_and_drops_short() {
    let f = |s: &str| s.chars().map(|c| c == '1').collect::<Vec<_>>();
    assert_eq!(runs(&f("0011100111000"), 2, 1), vec![(2, 10)]);
    assert_eq!(runs(&f("0011100011100"), 2, 1), vec![(2, 5), (8, 11)]);
    assert_eq!(runs(&f("1100000001"), 0, 2), vec![(0, 2)]);
    assert!(runs(&f(""), 2, 1).is_empty());
}

#[test]
fn layout_smoothing() {
    use Layout::*;
    let short = (1.5 * FPS) as usize - 1;
    let mut v: Vec<Layout> = [vec![Full; 50], vec![Dual; short], vec![Full; 50]].concat();
    smooth_layouts(&mut v);
    assert!(v.iter().all(|l| *l == Full), "不到 1.5 秒的抖動抹平");
    let mut v: Vec<Layout> = [vec![Full; 50], vec![Dual; short + 1], vec![Full; 50]].concat();
    smooth_layouts(&mut v);
    assert_eq!(
        v.iter().filter(|l| **l == Dual).count(),
        short + 1,
        "1.5 秒以上的保留"
    );
    let mut v: Vec<Layout> = [vec![Dual; 5], vec![Full; 50]].concat();
    smooth_layouts(&mut v);
    assert_eq!(v[0], Dual, "開頭沒有前一段，不動");
}

#[test]
fn one_line_label_needs_picture_too() {
    // 10/27：普吉島淹水的「翻攝 X」跟 iPhone 新聞靜圖的「翻攝 X」字形一樣，畫面完全不像
    let mut set = one_still_set();
    set.templates[0].generic = true;
    let mut f = frame(true);
    f.tmpl = 0;
    f.iou = 0.95;
    f.sims = vec![0.1];
    assert!(
        !label_hit(&f, &set),
        "只有一行的來源字，字形再像也不能單獨遮"
    );
    f.sims = vec![0.7];
    assert!(
        !label_hit(&f, &set),
        "畫面有幾分像也不算（10/27 淹水畫面一瞬間 0.70）"
    );
    // 真的是那支影片：畫面跟靜圖幾乎一樣，靠畫面相似（plan_masks 的 SIM_NCC）照樣遮
    f.sims = vec![SIM_NCC];
    let n = 4 * FPS as usize;
    let frames: Vec<FrameInfo> = (0..n).map(|_| f.clone()).collect();
    assert_eq!(
        plan_masks(&frames, &set, (0, n)).len(),
        1,
        "畫面幾乎一樣照樣遮"
    );
}

#[test]
fn label_hit_rules() {
    let set = one_still_set();
    let mut f = frame(true);
    f.sims = vec![0.0];
    f.tmpl = 0;
    f.iou = 0.62;
    assert!(label_hit(&f, &set), "≥0.62 直接命中");
    f.iou = 0.5;
    assert!(!label_hit(&f, &set), "0.45～0.62 畫面不像不算");
    f.sims = vec![0.6];
    assert!(label_hit(&f, &set), "0.45～0.62 加上畫面 NCC ≥0.6");
    f.iou = 0.44;
    assert!(!label_hit(&f, &set));
    f.tmpl = -1;
    f.iou = 0.9;
    assert!(!label_hit(&f, &set), "沒有樣板");
}

/// 第三段只是讓第二段不是最後一段（最後一段的結尾規則不一樣，另外測）
const TITLES: &str = "第一段\n川普關稅大棒再揮向盟友\n=======\n第二段\n伊朗忍者部隊潛入以色列境內\n=======\n第三段\n中國人口將跌破十四億失業仍暴增\n";

/// 時間軸：廣告 a 秒 → 節目 b 秒 → 廣告 c 秒 …，OCR 每 2 秒一張，節目裡填 `seg` 段的標題
fn timeline(parts: &[(bool, usize, usize)]) -> (Vec<FrameInfo>, BTreeMap<usize, String>) {
    let fps = FPS as usize;
    let mut frames = Vec::new();
    let mut ocr = BTreeMap::new();
    let text = |seg: usize| {
        [
            "",
            "川普關稅大棒再揮向盟友",
            "伊朗忍者部隊潛入以色列境內",
            "中國人口將跌破十四億失業仍暴增",
        ][seg]
    };
    for &(program, sec, seg) in parts {
        let start = frames.len();
        for i in 0..sec * fps {
            let mut f = frame(program);
            // 每個區塊第一格當成鏡頭切換
            if i == 0 {
                f.cut_diff = 50.0;
            }
            frames.push(f);
        }
        if program {
            for k in (start..frames.len()).step_by(2 * fps) {
                ocr.insert(k, text(seg).to_string());
            }
        }
    }
    (frames, ocr)
}

#[test]
fn segments_complete_incomplete_and_rerun() {
    let titles = parse_titles(TITLES);
    let (frames, ocr) = timeline(&[
        (false, 10, 0),
        (true, 60, 1),
        (false, 10, 0),
        (true, 40, 2),
        (false, 10, 0),
        (true, 20, 2),
        (false, 10, 0),
    ]);
    let mut log = String::new();
    let segs = plan_segments(&frames, &ocr, &titles, &mut log);
    assert_eq!(segs.len(), 2);
    let fps = FPS as usize;
    assert_eq!(segs[0].n, 1);
    assert_eq!(segs[0].start(), 10 * fps);
    assert_eq!(segs[0].end(), 70 * fps - END_TRIM);
    assert!(segs[0].complete());
    assert_eq!(segs[1].n, 2);
    assert_eq!(
        segs[1].pieces.len(),
        1,
        "後面又出現的第 2 段（預告／重播）不收"
    );
    assert!(log.contains("又出現（預告／重播），不收"), "{log}");

    // 素材斷在第 2 段中間 → 開頭完整、結尾不完整（監看時＝錄製中）
    let cut = 10 + 60 + 10 + 30;
    let partial = &frames[..cut * fps];
    let ocr2: BTreeMap<usize, String> = ocr
        .range(..cut * fps)
        .map(|(k, v)| (*k, v.clone()))
        .collect();
    let segs = plan_segments(partial, &ocr2, &titles, &mut String::new());
    assert!(segs[0].complete());
    assert!(segs[1].start_ok && !segs[1].end_ok);
    // 結尾後才剛進廣告 3 秒（不到 5 秒）也還不算完整
    let cut = 10 + 60 + 10 + 40 + 3;
    let segs = plan_segments(&frames[..cut * fps], &ocr, &titles, &mut String::new());
    assert!(!segs[1].end_ok);
    let cut = 10 + 60 + 10 + 40 + 5;
    let segs = plan_segments(&frames[..cut * fps], &ocr, &titles, &mut String::new());
    assert!(segs[1].end_ok);

    // 素材從節目中間開始 → 開頭不完整
    let segs = plan_segments(
        &frames[20 * fps..],
        &BTreeMap::new(),
        &titles,
        &mut String::new(),
    );
    assert!(segs.is_empty(), "沒有 OCR 對到文稿的區塊略過");
    let ocr3: BTreeMap<usize, String> = ocr
        .iter()
        .filter(|(k, _)| **k >= 20 * fps)
        .map(|(k, v)| (k - 20 * fps, v.clone()))
        .collect();
    let segs = plan_segments(&frames[20 * fps..], &ocr3, &titles, &mut String::new());
    assert!(!segs[0].start_ok);
}

#[test]
fn clock_ends_last_segment_only_past_cutoff() {
    assert_eq!(parse_clock("23:59:30"), Some(86370));
    assert_eq!(parse_clock("23：59"), Some(86340));
    assert_eq!(parse_clock("2359"), Some(86340));
    assert_eq!(parse_clock("235930"), Some(86370));
    assert_eq!(parse_clock(""), None);
    assert_eq!(parse_clock("25:00"), None);
    let fps = FPS as usize;
    let cutoff = 86370;
    // 節目到第 60 秒，之後非節目（中間廣告或收尾，亮度不黑）
    let (frames, _) = timeline(&[(true, 60, 3), (false, 180, 0)]);
    let e = 60 * fps;
    assert!(
        !clock_end_ok(&frames, e, 86369.0, cutoff),
        "還沒到時間：可能是中間廣告，要等"
    );
    assert!(
        clock_end_ok(&frames, e, 86370.0, cutoff),
        "過了時間、節目沒回來＝結束"
    );
    assert!(clock_end_ok(&frames, e, 86440.0, cutoff), "錄過午夜也算");
    assert!(
        !clock_end_ok(&frames[..e + 3 * fps], e, 86440.0, cutoff),
        "標題條消失才 3 秒，可能只是素材斷在節目中間"
    );
    let (on_air, _) = timeline(&[(true, 240, 3)]);
    assert!(
        !clock_end_ok(&on_air, e, 86440.0, cutoff),
        "節目還在播（超時）不算"
    );
}

#[test]
fn last_segment_joins_after_ads_and_waits_for_black() {
    // 10/27 第 6 段：播 → 廣告 → 又播 → 廣告 → 收黑
    let titles = parse_titles(TITLES);
    let fps = FPS as usize;
    let (mut frames, ocr) = timeline(&[
        (false, 10, 0),
        (true, 60, 2),
        (false, 10, 0),
        (true, 60, 3),
        (false, 270, 0),
        (true, 80, 3),
        (false, 10, 0),
        (false, 60, 0),
    ]);
    let black = (10 + 60 + 10 + 60 + 270 + 80 + 10) * fps;
    frames[black..].iter_mut().for_each(|f| f.luma = 16.0);
    let mut log = String::new();
    let segs = plan_segments(&frames, &ocr, &titles, &mut log);
    let last = segs.iter().find(|s| s.n == 3).unwrap();
    assert_eq!(last.pieces.len(), 2, "廣告後回來的接在後面：{log}");
    assert_eq!(
        last.pieces[0],
        (80 * fps, 140 * fps - END_TRIM),
        "第一片結尾也提早收"
    );
    assert_eq!(last.pieces[1], (410 * fps, 490 * fps - END_TRIM));
    assert!(piece_after_break(last, 0) && piece_after_break(last, 1));
    assert!(last.complete());

    // 第一次進廣告就停在這裡：還沒收黑，不能算完整（以前會在這裡就出片）
    let cut = (10 + 60 + 10 + 60 + 30) * fps;
    let ocr2: BTreeMap<usize, String> = ocr.range(..cut).map(|(k, v)| (*k, v.clone())).collect();
    let segs = plan_segments(&frames[..cut], &ocr2, &titles, &mut String::new());
    let last = segs.iter().find(|s| s.n == 3).unwrap();
    assert!(last.start_ok && !last.end_ok);
    // 收黑還不到 5 秒也還不算
    let segs = plan_segments(
        &frames[..black + 4 * fps],
        &ocr,
        &titles,
        &mut String::new(),
    );
    assert!(!segs.iter().find(|s| s.n == 3).unwrap().end_ok);
    // 沒收黑（2400 直接接別的節目）：結尾後錄滿 8 分鐘也算結束
    frames.iter_mut().for_each(|f| f.luma = 100.0);
    frames.extend((0..LAST_GAP_SECS as usize * fps).map(|_| frame(false)));
    assert!(plan_segments(&frames, &ocr, &titles, &mut String::new())
        .iter()
        .find(|s| s.n == 3)
        .unwrap()
        .complete());
}

/// 播出母帶：中間的段落拆成兩個檔匯出（12/10 第 7 段就是 03＋04，這裡換成不是最後一段的第 1 段），
/// 中間隔著片頭。母帶模式要接成一段；側錄模式照舊只取一塊（廣告後再出現的可能是重播）
#[test]
fn master_joins_middle_segment_across_files() {
    let titles =
        parse_titles("第一段\n美國紐約地鐵站爆發槍擊案警方全面封鎖\n帝國之盾特遣隊巡邏兩百個車站\n北美洲聖嬰現象引發末日洪災\n=======\n第二段\n黛安娜王妃復仇戰袍拍出兩億\n");
    fn add(
        frames: &mut Vec<FrameInfo>,
        ocr: &mut BTreeMap<usize, String>,
        sec: usize,
        texts: &[&str],
    ) {
        let fps = FPS as usize;
        let start = frames.len();
        for i in 0..sec * fps {
            let mut f = frame(!texts.is_empty());
            if i == 0 {
                f.cut_diff = 50.0;
            }
            frames.push(f);
        }
        for (j, k) in (start..frames.len()).step_by(2 * fps).enumerate() {
            if !texts.is_empty() {
                ocr.insert(k, texts[j * texts.len() / (sec / 2)].to_string());
            }
        }
    }
    let fps = FPS as usize;
    let (mut frames, mut ocr) = (Vec::new(), BTreeMap::new());
    add(&mut frames, &mut ocr, 12, &[]); // 01 片頭
    add(
        &mut frames,
        &mut ocr,
        120,
        &[
            "美國紐約地鐵站爆發槍擊案警方全面封鎖",
            "帝國之盾特遣隊巡邏兩百個車站",
        ],
    );
    add(&mut frames, &mut ocr, 24, &[]); // 01 片尾＋02 片頭
    add(
        &mut frames,
        &mut ocr,
        60,
        &["帝國之盾特遣隊巡邏兩百個車站", "北美洲聖嬰現象引發末日洪災"],
    );
    add(&mut frames, &mut ocr, 24, &[]);
    add(&mut frames, &mut ocr, 60, &["黛安娜王妃復仇戰袍拍出兩億"]);
    add(&mut frames, &mut ocr, 12, &[]);

    let mut log = String::new();
    let segs = plan_segments_with(&frames, &ocr, &titles, true, &mut log);
    let one = segs.iter().find(|s| s.n == 1).unwrap();
    assert_eq!(one.pieces.len(), 2, "母帶：前後兩個檔接成一段：{log}");
    assert_eq!(one.pieces[1].0, 156 * fps);
    assert!(one.complete() && piece_after_break(one, 1), "{log}");
    assert!(log.contains("第 1 段片頭後在"), "{log}");

    // 側錄模式不變：只取一塊
    let segs = plan_segments(&frames, &ocr, &titles, &mut String::new());
    assert_eq!(segs.iter().find(|s| s.n == 1).unwrap().pieces.len(), 1);
}

/// 11/09：21:51 開場提要念第 1 段第一條標題 14 秒 → 廣告 → 21:55 正式第 1 段（標題一條一條換到最後）。
/// 以前取第一次出現的：14 秒的開場提要被當成第 1 段出片，正式的被當成重播丟掉
#[test]
fn cold_open_teaser_is_not_segment_one() {
    let titles = parse_titles("第一段\n藍營華山論劍找戰犯趙少康再遭點名\n國民黨沒有人碰過這條線對吧\n才遭柯吃豆腐蔣萬安就一步一步往柯要的地方退\n=======\n第二段\n伊朗忍者部隊潛入以色列境內\n");
    let l = [
        "藍營華山論劍找戰犯趙少康再遭點名",
        "國民黨沒有人碰過這條線對吧",
        "才遭柯吃豆腐蔣萬安就一步一步往柯要的地方退",
    ];
    fn add(
        frames: &mut Vec<FrameInfo>,
        ocr: &mut BTreeMap<usize, String>,
        program: bool,
        sec: usize,
        texts: &[&str],
    ) {
        let fps = FPS as usize;
        let start = frames.len();
        for i in 0..sec * fps {
            let mut f = frame(program);
            if i == 0 {
                f.cut_diff = 50.0;
            }
            frames.push(f);
        }
        if program && !texts.is_empty() {
            let n = (sec * fps).div_ceil(2 * fps);
            for (j, k) in (start..frames.len()).step_by(2 * fps).enumerate() {
                ocr.insert(k, texts[j * texts.len() / n].to_string());
            }
        }
    }
    let fps = FPS as usize;
    let (mut frames, mut ocr) = (Vec::new(), BTreeMap::new());
    add(&mut frames, &mut ocr, false, 10, &[]);
    add(&mut frames, &mut ocr, true, 14, &l[..1]); // 開場提要
    add(&mut frames, &mut ocr, false, 30, &[]);
    add(&mut frames, &mut ocr, true, 120, &l); // 正式第 1 段
    add(&mut frames, &mut ocr, false, 10, &[]);
    add(
        &mut frames,
        &mut ocr,
        true,
        60,
        &["伊朗忍者部隊潛入以色列境內"],
    );
    add(&mut frames, &mut ocr, false, 10, &[]);
    let upto = |sec: usize| -> (Vec<FrameInfo>, BTreeMap<usize, String>) {
        (
            frames[..sec * fps].to_vec(),
            ocr.range(..sec * fps)
                .map(|(k, v)| (*k, v.clone()))
                .collect(),
        )
    };

    let mut log = String::new();
    let segs = plan_segments(&frames, &ocr, &titles, &mut log);
    let one = segs.iter().find(|s| s.n == 1).unwrap();
    assert_eq!(one.start(), 54 * fps, "取播到最後標題的那次：{log}");
    assert!(one.complete());
    assert!(log.contains("開場預告"), "{log}");
    // 第 2 段不受影響（它是文稿最後一段，要收黑才算結束，這裡只看開頭）
    let two = segs.iter().find(|s| s.n == 2).unwrap();
    assert!(two.start_ok && two.start() == 184 * fps, "{log}");

    // 監看中：只錄到開場提要（正式的還沒開始）→ 14 秒、沒播到最後的標題 → 不出片
    let (f, o) = upto(54);
    let segs = plan_segments(&f, &o, &titles, &mut String::new());
    assert!(!segs[0].complete(), "開場提要不能自己出片");
    // 正式的才播 20 秒（還沒長到兩倍）：仍取開場提要，但後面那次正在錄 → 先等
    let (f, o) = upto(74);
    let segs = plan_segments(&f, &o, &titles, &mut String::new());
    assert!(!segs[0].complete());
    // 正式的播 40 秒（兩倍以上）：改取正式的，錄製中
    let (f, o) = upto(94);
    let segs = plan_segments(&f, &o, &titles, &mut String::new());
    assert_eq!(segs[0].start(), 54 * fps);
    assert!(segs[0].start_ok && !segs[0].end_ok);
}

#[test]
fn earlier_segment_reappearing_is_not_joined() {
    // 第 1 段在後面又出現（預告／重播）：只有最後一段會接回來
    let titles = parse_titles(TITLES);
    let (frames, ocr) = timeline(&[
        (false, 10, 0),
        (true, 60, 1),
        (false, 10, 0),
        (true, 40, 1),
        (false, 10, 0),
    ]);
    let segs = plan_segments(&frames, &ocr, &titles, &mut String::new());
    assert_eq!(segs[0].pieces.len(), 1);
}

#[test]
fn split_inside_block_without_ads() {
    let titles = parse_titles(TITLES);
    let fps = FPS as usize;
    let (mut frames, mut ocr) =
        timeline(&[(false, 10, 0), (true, 60, 1), (true, 60, 2), (false, 10, 0)]);
    // 兩段中間沒有廣告：timeline 會在 70 秒處放鏡頭切換，OCR 換段點對齊到那裡
    let segs = plan_segments(&frames, &ocr, &titles, &mut String::new());
    assert_eq!(segs.len(), 2);
    assert_eq!(segs[0].end(), 70 * fps - END_TRIM);
    assert_eq!(segs[1].start(), 70 * fps);
    assert!(segs[0].complete() && segs[1].complete(), "換段點算完整");
    // 雜訊：區塊裡只出現 2 次的段落不算
    frames.truncate(74 * fps);
    ocr.retain(|k, _| *k < 74 * fps);
    let segs = plan_segments(&frames, &ocr, &titles, &mut String::new());
    assert_eq!(segs.len(), 1);
}

#[test]
fn logo_end_finds_dissolve_finish() {
    let logo = GrayImage::from_fn(80, 45, |x, y| image::Luma([((x * 7 + y * 3) % 200) as u8]));
    let studio = GrayImage::from_fn(80, 45, |x, y| image::Luma([((y * 11 + x) % 180) as u8]));
    let frames: Vec<GrayImage> = [
        vec![studio.clone(); 5],
        vec![logo.clone(); 10],
        vec![studio.clone(); 5],
    ]
    .concat();
    assert_eq!(logo_end(&logo, &frames), Some(15));
    assert_eq!(
        logo_end(&logo, &[studio.clone(), studio]),
        None,
        "沒看到 Logo"
    );
    assert_eq!(refine_window(1000), (1000 - 179, 179 + 58));
    assert_eq!(refine_window(10), (0, 10 + 58));
}

#[test]
fn masks_from_label_hits() {
    let set = one_still_set();
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..60 * fps)
        .map(|_| {
            let mut f = frame(true);
            f.sims = vec![0.1];
            f
        })
        .collect();
    // 20～30 秒來源字命中；中間 1 秒斷掉（≤2 秒補起來）；19 秒處有鏡頭切換（往前延伸到那裡）
    for f in &mut frames[20 * fps..30 * fps] {
        f.tmpl = 0;
        f.iou = 0.8;
    }
    for f in &mut frames[24 * fps..25 * fps] {
        f.tmpl = -1;
    }
    frames[19 * fps].cut_diff = 40.0;
    let m = plan_masks(&frames, &set, (0, frames.len()));
    assert_eq!(m.len(), 1, "{m:?}");
    assert_eq!(m[0].start, 19 * fps);
    assert_eq!(m[0].end, 30 * fps);
    assert!(m[0].by_label);
    assert!((m[0].iou - 0.8).abs() < 1e-6);
    // 範圍外的不遮
    assert!(plan_masks(&frames, &set, (0, 10 * fps)).is_empty());
}

#[test]
fn whole_shot_is_masked_and_flash_is_not_a_cut() {
    // 10/28 第 3 段攤販監視器：鏡頭 10～24 秒，只有 12～14 秒跟截圖幾乎一樣；18 秒爆炸閃光（亮度暴衝又回來）
    let set = one_still_set();
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..40 * fps)
        .map(|_| {
            let mut f = frame(true);
            f.sims = vec![0.3];
            f
        })
        .collect();
    frames[10 * fps].cut_diff = 60.0;
    frames[24 * fps].cut_diff = 60.0;
    // 整個鏡頭都看得到同一個來源字（字形 0.42：不夠單獨當證據，夠確認還在同一支影片）
    for f in &mut frames[10 * fps..24 * fps] {
        f.tmpl = 0;
        f.iou = 0.42;
    }
    for f in &mut frames[12 * fps..14 * fps] {
        f.sims = vec![0.95];
    }
    frames[18 * fps].cut_diff = 45.0;
    for f in &mut frames[18 * fps..18 * fps + 5] {
        f.luma = 200.0;
    }
    frames[18 * fps + 5].cut_diff = 45.0;
    assert!(!is_shot_cut(&frames, 18 * fps), "閃光不算換鏡頭");
    assert!(is_shot_cut(&frames, 24 * fps));
    let m = plan_masks(&frames, &set, (0, frames.len()));
    assert_eq!(m.len(), 1, "{m:?}");
    assert_eq!(
        (m[0].start, m[0].end),
        (10 * fps, 24 * fps),
        "整個鏡頭都遮，包含爆炸那幾秒"
    );
    assert!(!m[0].by_label);
}

#[test]
fn whole_shot_stops_where_the_source_label_disappears() {
    // 10/29 第 5 段 1:04–1:14：棚內電子板（沒有來源字）10 秒慢慢放大到素材，中間沒有硬切；
    // 素材（有來源字）20～25 秒，21 秒跟截圖一樣 → 電子板不遮
    let set = one_still_set();
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..40 * fps)
        .map(|_| {
            let mut f = frame(true);
            f.sims = vec![0.2];
            f
        })
        .collect();
    frames[10 * fps].cut_diff = 60.0;
    frames[25 * fps].cut_diff = 60.0;
    for f in &mut frames[20 * fps..25 * fps] {
        f.tmpl = 0;
        f.iou = 0.5;
    }
    for f in &mut frames[21 * fps..22 * fps] {
        f.sims = vec![0.95];
    }
    let m = plan_masks(&frames, &set, (0, frames.len()));
    assert_eq!(m.len(), 1, "{m:?}");
    assert_eq!(
        (m[0].start, m[0].end),
        (20 * fps, 25 * fps),
        "只遮有來源字的部分"
    );
    // 素材沒有來源字（靜圖也沒有樣板）→ 照舊整個鏡頭遮
    let mut set = set;
    set.stills[0].template = None;
    let m = plan_masks(&frames, &set, (0, frames.len()));
    assert_eq!((m[0].start, m[0].end), (10 * fps, 25 * fps));
}

#[test]
fn same_still_masks_close_together_merge() {
    // 10/28 電工：同一支影片中間夾一個不像的鏡頭（5 秒）→ 接起來（靜圖沒有來源字：整個鏡頭遮不受來源字限制）
    let mut set = one_still_set();
    set.stills[0].template = None;
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..40 * fps)
        .map(|_| {
            let mut f = frame(true);
            f.sims = vec![0.1];
            f
        })
        .collect();
    for k in [10, 14, 19, 23] {
        frames[k * fps].cut_diff = 60.0;
    }
    for i in (11 * fps..12 * fps).chain(20 * fps..21 * fps) {
        frames[i].sims = vec![0.95];
    }
    // 中間那個鏡頭是另一個鏡頭（14、19 秒換鏡頭）：規則不併（可能是棚內，11/06 第 2 段 7:55 手板），
    // 交給 AI 的相鄰鏡頭判斷
    let m = plan_masks(&frames, &set, (0, frames.len()));
    assert_eq!(
        m.iter()
            .map(|x| (x.start / fps, x.end / fps))
            .collect::<Vec<_>>(),
        vec![(10, 14), (19, 23)],
        "{m:?}"
    );
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let c = ai_candidates(&frames, &set, &seg, &m);
    assert!(
        c.iter()
            .any(|c| c.kind == AiKind::Scene && (c.start, c.end) == (14 * fps, 19 * fps)),
        "{c:?}"
    );
    // 同一個鏡頭裡判斷斷了 5 秒（中間沒換鏡頭）：照樣併
    frames[14 * fps].cut_diff = 0.0;
    frames[19 * fps].cut_diff = 0.0;
    let m = plan_masks(&frames, &set, (0, frames.len()));
    assert_eq!(m.len(), 1, "{m:?}");
    assert_eq!((m[0].start, m[0].end), (10 * fps, 23 * fps));
    // 隔太遠（> 8 秒）不接
    for f in &mut frames[20 * fps..21 * fps] {
        f.sims = vec![0.1];
    }
    frames[33 * fps].cut_diff = 60.0;
    frames[36 * fps].cut_diff = 60.0;
    for f in &mut frames[34 * fps..35 * fps] {
        f.sims = vec![0.95];
    }
    assert_eq!(plan_masks(&frames, &set, (0, frames.len())).len(), 2);
}

/// 10/20 第 2 段 8:42–9:00：雙框特寫（像靜圖）有遮、中間遠景（不像、來源字比不到）沒遮，
/// 前後是同一張靜圖 → 空檔交給 AI；AI 說同一個來源就接成一段
#[test]
fn gap_between_same_source_masks_goes_to_ai() {
    let set = one_still_set();
    let fps = FPS as usize;
    let n = 120 * fps;
    let frames: Vec<FrameInfo> = (0..n)
        .map(|_| FrameInfo {
            program: true,
            layout: Layout::Dual,
            luma: 100.0,
            cut_diff: 0.0,
            tmpl: -1,
            iou: 0.0,
            label_lines: 0,
            sims: vec![0.2],
        })
        .collect();
    let seg = Segment {
        n: 2,
        pieces: vec![(0, n)],
        start_ok: true,
        end_ok: true,
    };
    let m = |a: usize, b: usize| MaskSeg {
        start: a * fps,
        end: b * fps,
        layout: Layout::Dual,
        still: 0,
        by_label: false,
        iou: 0.0,
        ai: false,
        note: None,
        rotate_pool: Vec::new(),
    };
    let mut masks = vec![m(20, 25), m(43, 50)];
    // 雙框遮罩前後的鏡頭也會另外問（相鄰鏡頭），這裡只看空檔
    let c: Vec<AiCandidate> = ai_candidates(&frames, &set, &seg, &masks)
        .into_iter()
        .filter(|c| c.kind == AiKind::Gap)
        .collect();
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!(
        (c[0].start, c[0].end, c[0].kind),
        (25 * fps, 43 * fps, AiKind::Gap)
    );
    assert_eq!(c[0].stills, vec![0]);
    assert_eq!(c[0].samples.len(), 3);
    assert!(c[0].samples.iter().all(|&s| s > 25 * fps && s < 43 * fps));
    apply_ai(&frames, &mut masks, &c[0]);
    assert_eq!(masks.len(), 1);
    assert_eq!((masks[0].start, masks[0].end), (20 * fps, 50 * fps));
    assert!(masks[0].ai);
    // 空檔超過 60 秒、或版型不同就不問
    let far = vec![m(0, 5), m(70, 75)];
    assert!(ai_candidates(&frames, &set, &seg, &far)
        .iter()
        .all(|c| c.kind != AiKind::Gap));
}

#[test]
fn weak_scores_go_to_ai_and_become_a_mask() {
    let set = one_still_set();
    let fps = FPS as usize;
    let n = 60 * fps;
    let mut frames: Vec<FrameInfo> = (0..n)
        .map(|_| FrameInfo {
            program: true,
            layout: Layout::Full,
            luma: 100.0,
            cut_diff: 0.0,
            tmpl: -1,
            iou: 0.0,
            label_lines: 0,
            sims: vec![0.1],
        })
        .collect();
    // 10～14 秒：來源字分數 0.3（灰色地帶，兩行來源字）
    for f in &mut frames[10 * fps..14 * fps] {
        f.tmpl = 0;
        f.iou = 0.3;
        f.label_lines = 2;
    }
    let seg = Segment {
        n: 1,
        pieces: vec![(0, n)],
        start_ok: true,
        end_ok: true,
    };
    let mut masks = Vec::new();
    let c = ai_candidates(&frames, &set, &seg, &masks);
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!(
        (c[0].start, c[0].end, c[0].kind),
        (10 * fps, 14 * fps, AiKind::Weak)
    );
    apply_ai(&frames, &mut masks, &c[0]);
    assert_eq!(masks.len(), 1);
    assert!(masks[0].ai && masks[0].by_label);
    // 分數很低（< 0.15）不問
    for f in &mut frames[10 * fps..14 * fps] {
        f.iou = 0.1;
    }
    assert!(ai_candidates(&frames, &set, &seg, &[]).is_empty());
    // 灰色地帶太短（< 2 秒）不問
    for f in &mut frames[10 * fps..11 * fps] {
        f.iou = 0.3;
    }
    assert!(ai_candidates(&frames, &set, &seg, &[]).is_empty());
}

/// 灰色地帶很多時，空檔還是一定會問（不會被次數上限擠掉）
#[test]
fn gaps_are_never_dropped_by_the_weak_limit() {
    let set = one_still_set();
    let fps = FPS as usize;
    let n = 300 * fps;
    let mut frames: Vec<FrameInfo> = (0..n)
        .map(|_| FrameInfo {
            program: true,
            layout: Layout::Dual,
            luma: 100.0,
            cut_diff: 0.0,
            tmpl: -1,
            iou: 0.0,
            label_lines: 0,
            sims: vec![0.1],
        })
        .collect();
    // 前 200 秒每 6 秒有一段 3 秒的灰色地帶（共 33 處，超過上限）
    for k in 0..33 {
        for f in &mut frames[k * 6 * fps..(k * 6 + 3) * fps] {
            f.tmpl = 0;
            f.iou = 0.3;
            f.label_lines = 2;
        }
    }
    let seg = Segment {
        n: 2,
        pieces: vec![(0, n)],
        start_ok: true,
        end_ok: true,
    };
    let m = |a: usize, b: usize| MaskSeg {
        start: a * fps,
        end: b * fps,
        layout: Layout::Dual,
        still: 0,
        by_label: false,
        iou: 0.0,
        ai: false,
        note: None,
        rotate_pool: Vec::new(),
    };
    let masks = vec![m(250, 255), m(270, 280)];
    let c = ai_candidates(&frames, &set, &seg, &masks);
    assert_eq!(
        c.iter().filter(|c| c.kind == AiKind::Weak).count(),
        AI_MAX_WEAK_PER_SEGMENT
    );
    assert!(
        c.iter()
            .any(|c| c.kind == AiKind::Gap && c.start == 255 * fps),
        "{c:?}"
    );
}

fn mask(a: usize, b: usize, layout: Layout, still: usize) -> MaskSeg {
    let fps = FPS as usize;
    MaskSeg {
        start: a * fps,
        end: b * fps,
        layout,
        still,
        by_label: false,
        iou: 0.0,
        ai: false,
        note: None,
        rotate_pool: Vec::new(),
    }
}

/// 11/02 第 2 段 3:52–3:56：滿版遮罩、4 秒沒遮的滿版近景、雙框遮罩 → 近景接到前面的滿版
#[test]
fn sandwich_gap_between_full_and_dual_is_filled() {
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..60 * fps).map(|_| frame(true)).collect();
    for f in &mut frames[24 * fps..] {
        f.layout = Layout::Dual;
    }
    let m = fill_sandwich_gaps(
        &frames,
        &[mask(10, 20, Layout::Full, 0), mask(24, 30, Layout::Dual, 1)],
    );
    assert_eq!(m.len(), 2, "{m:?}");
    assert_eq!(
        (m[0].start, m[0].end, m[0].layout),
        (10 * fps, 24 * fps, Layout::Full)
    );
    assert_eq!(m[0].note, Some(SANDWICH_NOTE));
    assert_eq!((m[1].start, m[1].end), (24 * fps, 30 * fps));
    // 空檔是雙框 → 接到後面的雙框
    for f in &mut frames[20 * fps..24 * fps] {
        f.layout = Layout::Dual;
    }
    let m = fill_sandwich_gaps(
        &frames,
        &[mask(10, 20, Layout::Full, 0), mask(24, 30, Layout::Dual, 1)],
    );
    assert_eq!((m[0].end, m[1].start), (20 * fps, 20 * fps), "{m:?}");
    // 前後都是滿版、不同靜圖 → 中間接到前一段
    let frames: Vec<FrameInfo> = (0..60 * fps).map(|_| frame(true)).collect();
    let m = fill_sandwich_gaps(
        &frames,
        &[mask(10, 20, Layout::Full, 0), mask(25, 30, Layout::Full, 1)],
    );
    assert_eq!((m[0].end, m[1].start, m[1].still), (25 * fps, 25 * fps, 1));
}

#[test]
fn long_gap_or_non_program_is_not_filled() {
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..60 * fps).map(|_| frame(true)).collect();
    let far = [mask(10, 20, Layout::Full, 0), mask(29, 35, Layout::Full, 1)];
    assert_eq!(
        fill_sandwich_gaps(&frames, &far),
        far.to_vec(),
        "超過 8 秒不補"
    );
    for f in &mut frames[20 * fps..24 * fps] {
        f.program = false;
    }
    let near = [mask(10, 20, Layout::Full, 0), mask(25, 30, Layout::Full, 1)];
    assert_eq!(
        fill_sandwich_gaps(&frames, &near),
        near.to_vec(),
        "中間不是節目畫面（廣告）不補"
    );
}

#[test]
fn segment_masks_fill_sandwich_gaps() {
    // 兩支不同靜圖的滿版素材中間隔 4 秒：以前會露出來，現在補起來
    let mut set = one_still_set();
    set.stills[0].template = None;
    let mut s2 = set.stills[0].clone();
    s2.name = "t.jpg".into();
    set.stills.push(s2);
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..60 * fps)
        .map(|_| {
            let mut f = frame(true);
            f.sims = vec![0.1, 0.1];
            f
        })
        .collect();
    for k in [10, 20, 24, 30] {
        frames[k * fps].cut_diff = 60.0;
    }
    for f in &mut frames[12 * fps..13 * fps] {
        f.sims = vec![0.95, 0.1];
    }
    for f in &mut frames[26 * fps..27 * fps] {
        f.sims = vec![0.1, 0.95];
    }
    let seg = Segment {
        n: 2,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    // 20、24 秒都換鏡頭：中間 4 秒是另一個鏡頭（11/06 第 2 段 7:55 棚內手板），不直接補，交給 AI 的相鄰鏡頭
    let m = segment_masks(&frames, &set, &seg);
    assert_eq!(m.len(), 2, "{m:?}");
    assert_eq!(
        (m[0].start, m[0].end, m[1].start, m[1].end),
        (10 * fps, 20 * fps, 24 * fps, 30 * fps)
    );
    assert!(m.iter().all(|x| x.note.is_none()));
    // 同一個鏡頭裡（中間沒換鏡頭）判斷斷了 4 秒：直接補
    frames[20 * fps].cut_diff = 0.0;
    frames[24 * fps].cut_diff = 0.0;
    let m = segment_masks(&frames, &set, &seg);
    assert_eq!(m.first().map(|x| x.start), Some(10 * fps));
    assert_eq!(m.last().map(|x| x.end), Some(30 * fps));
    assert!(m.windows(2).all(|w| w[0].end == w[1].start), "{m:?}");
}

/// 11/02 第 2 段 8:25：滿版遮罩前後緊接的鏡頭（來源字不同）→ 問 AI 是不是同一場；說是就接上
#[test]
fn neighbor_shots_of_full_masks_go_to_ai() {
    let set = one_still_set();
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..120 * fps).map(|_| frame(true)).collect();
    for k in [17, 20, 25, 28] {
        frames[k * fps].cut_diff = 60.0;
    }
    let seg = Segment {
        n: 2,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let mut masks = vec![mask(20, 25, Layout::Full, 0)];
    let c = ai_candidates(&frames, &set, &seg, &masks);
    let scene: Vec<(usize, usize)> = c
        .iter()
        .filter(|c| c.kind == AiKind::Scene)
        .map(|c| (c.start, c.end))
        .collect();
    assert_eq!(
        scene,
        vec![(17 * fps, 20 * fps), (25 * fps, 28 * fps)],
        "{c:?}"
    );
    for c in c.iter().filter(|c| c.kind == AiKind::Scene) {
        assert_eq!(c.stills, vec![0]);
        apply_ai(&frames, &mut masks, c);
    }
    assert_eq!(masks.len(), 1);
    assert_eq!((masks[0].start, masks[0].end), (17 * fps, 28 * fps));
    assert_eq!(masks[0].note, Some(SCENE_NOTE));
    // 雙框不問；後面沒有鏡頭切換 → 最多看 15 秒
    let dual = vec![mask(20, 25, Layout::Dual, 0)];
    assert!(ai_candidates(&frames, &set, &seg, &dual)
        .iter()
        .all(|c| c.kind != AiKind::Scene));
    // 兩段同一張靜圖中間 10 秒（超過夾心 8 秒）→ 問空檔；中間 33 秒有換鏡頭 → 前後兩個鏡頭也各問一次相鄰鏡頭，空檔先處理
    let gap = vec![mask(25, 30, Layout::Full, 0), mask(40, 45, Layout::Full, 0)];
    frames[33 * fps].cut_diff = 60.0;
    let c = ai_candidates(&frames, &set, &seg, &gap);
    let at = |s: usize| {
        c.iter()
            .filter(|c| c.start == s * fps)
            .map(|c| c.kind)
            .collect::<Vec<_>>()
    };
    assert_eq!(at(30), vec![AiKind::Gap, AiKind::Scene], "{c:?}");
    assert!(
        c.iter()
            .any(|c| c.kind == AiKind::Scene && (c.start, c.end) == (33 * fps, 40 * fps)),
        "{c:?}"
    );
    // 空檔被判不同、相鄰鏡頭被判同一場 → 只接那個鏡頭
    let mut m2 = gap.clone();
    let scene = c
        .iter()
        .find(|c| c.kind == AiKind::Scene && c.start == 30 * fps)
        .unwrap();
    apply_ai(&frames, &mut m2, scene);
    assert_eq!((m2[0].end, m2[1].start), (33 * fps, 40 * fps));
    // 空檔判同一個來源 → 整段接起來，之後的相鄰鏡頭不再動
    let mut m3 = gap.clone();
    for c in c
        .iter()
        .filter(|c| c.start >= 30 * fps && c.end <= 40 * fps)
    {
        apply_ai(&frames, &mut m3, c);
    }
    assert_eq!(m3.len(), 1);
    assert_eq!((m3[0].start, m3[0].end), (25 * fps, 45 * fps));
    // 前後沒有鏡頭切換：前一段往後、後一段往前會是同一塊，只問一次
    frames[33 * fps].cut_diff = 0.0;
    let c = ai_candidates(&frames, &set, &seg, &gap);
    let inside: Vec<_> = c
        .iter()
        .filter(|c| c.kind == AiKind::Scene && c.start >= 30 * fps && c.end <= 40 * fps)
        .collect();
    assert_eq!(inside.len(), 1, "{c:?}");
    assert_eq!((inside[0].start, inside[0].end), (30 * fps, 40 * fps));
    let late = vec![mask(60, 70, Layout::Full, 0)];
    let c = ai_candidates(&frames, &set, &seg, &late);
    let lim = (SCENE_MAX_SECS * FPS) as usize;
    assert!(
        c.iter()
            .any(|c| c.kind == AiKind::Scene && (c.start, c.end) == (70 * fps, 70 * fps + lim)),
        "{c:?}"
    );
}

/// 11/20 第 5 段 6:44：遮罩後面的鏡頭寫著別的兩行來源字（「GTA 6紅色浩克」）→ 別支素材，不問 AI、不接。
/// 讀不到來源字（一行或沒有）、或還是同一個來源字的照舊問
#[test]
fn neighbor_shot_with_other_label_is_not_joined() {
    let set = one_still_set();
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..60 * fps).map(|_| frame(true)).collect();
    for k in [17, 20, 25, 28] {
        frames[k * fps].cut_diff = 60.0;
    }
    let seg = Segment {
        n: 5,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let masks = vec![mask(20, 25, Layout::Full, 0)];
    // 後面 25–28 秒：兩行來源字、比不到這張靜圖的樣板
    for f in &mut frames[25 * fps..28 * fps] {
        f.label_lines = 2;
        f.tmpl = -1;
    }
    // 前面 17–20 秒：兩行來源字、是同一個樣板
    for f in &mut frames[17 * fps..20 * fps] {
        f.label_lines = 2;
        f.tmpl = 0;
        f.iou = 0.85;
    }
    let scene = |frames: &[FrameInfo]| {
        ai_candidates(frames, &set, &seg, &masks)
            .into_iter()
            .filter(|c| c.kind == AiKind::Scene)
            .map(|c| (c.start / fps, c.end / fps))
            .collect::<Vec<_>>()
    };
    assert_eq!(scene(&frames), vec![(17, 20)]);
    // 別的來源字只有不到一半的格（其他格讀不到字）→ 照舊問
    for f in &mut frames[25 * fps + fps * 3 / 5..28 * fps] {
        f.label_lines = 1;
    }
    assert_eq!(scene(&frames), vec![(17, 20), (25, 28)]);
    // 12/28 修正：單行通用字（generic）遮罩本身幾乎無兩行字，切到明確兩行來源字鏡頭一律視為別支素材，不送 Scene
    let mut generic = set.clone();
    generic.templates[0].generic = true;
    for f in &mut frames[25 * fps..28 * fps] {
        f.label_lines = 2;
    }
    let c: Vec<_> = ai_candidates(&frames, &generic, &seg, &masks)
        .into_iter()
        .filter(|c| c.kind == AiKind::Scene)
        .map(|c| (c.start / fps, c.end / fps))
        .collect();
    assert!(c.is_empty(), "{c:?}");
}

/// 手動遮罩：一定遮，重疊的原本遮罩切掉重疊那截；沒指定靜圖就挑這段平均最像的
#[test]
fn manual_mask_overrides_and_picks_still() {
    let fps = FPS as usize;
    let mut masks = vec![mask(10, 20, Layout::Full, 0), mask(30, 40, Layout::Full, 0)];
    apply_manual(&mut masks, 15 * fps, 35 * fps, 0, Layout::Dual);
    let got: Vec<(usize, usize, Option<&str>)> = masks
        .iter()
        .map(|m| (m.start / fps, m.end / fps, m.note))
        .collect();
    assert_eq!(
        got,
        vec![(10, 15, None), (15, 35, Some(MANUAL_NOTE)), (35, 40, None)]
    );
    assert_eq!(masks[1].layout, Layout::Dual);
    // 整段蓋在一段遮罩裡面 → 那段拆成前後兩截
    let mut inside = vec![mask(10, 40, Layout::Full, 0)];
    apply_manual(&mut inside, 20 * fps, 25 * fps, 0, Layout::Full);
    assert_eq!(
        inside
            .iter()
            .map(|m| (m.start / fps, m.end / fps))
            .collect::<Vec<_>>(),
        vec![(10, 20), (20, 25), (25, 40)]
    );

    let mut set = one_still_set();
    let mut s2 = set.stills[0].clone();
    s2.name = "b.jpg".into();
    s2.template = None;
    set.stills.push(s2);
    let mut frames: Vec<FrameInfo> = (0..60 * fps)
        .map(|_| {
            let mut f = frame(true);
            f.sims = vec![0.2, 0.1];
            f
        })
        .collect();
    for f in &mut frames[20 * fps..30 * fps] {
        f.sims = vec![0.1, 0.4];
    }
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    assert_eq!(pick_still(&frames, &set, &seg, 20 * fps, 30 * fps), Some(1));
    assert_eq!(pick_still(&frames, &set, &seg, 0, 10 * fps), Some(0));
}

/// 手動遮罩跳過棚內：照換鏡頭、換版型切；碎鏡頭併進前一個；太長的切成幾截
#[test]
fn manual_shots_split_by_cut_and_layout() {
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..40 * fps).map(|_| frame(true)).collect();
    frames[5 * fps].cut_diff = 60.0;
    frames[5 * fps + 3].cut_diff = 60.0; // 0.1 秒的碎鏡頭
    for f in &mut frames[10 * fps..30 * fps] {
        f.layout = Layout::Dual;
    }
    frames[15 * fps].cut_diff = 15.0; // 雙框左框換畫面
    let got: Vec<(usize, usize, Layout)> = manual_shots(&frames, 0, 30 * fps)
        .iter()
        .map(|&(s, e, l)| (s * 10 / fps, e * 10 / fps, l))
        .collect();
    assert_eq!(
        got,
        vec![
            (0, 51, Layout::Full),
            (51, 100, Layout::Full),
            (100, 150, Layout::Dual),
            (150, 224, Layout::Dual),
            (224, 300, Layout::Dual)
        ],
        "{got:?}"
    );
}

/// 手動遮罩選好幾張：時段照版型切開，雙框那截用雙框圖、滿版那截用滿版圖
#[test]
fn manual_plan_splits_by_layout() {
    let fps = FPS as usize;
    let mut set = one_still_set();
    let mut dual = set.stills[0].clone();
    dual.name = "dual.jpg".into();
    dual.layout = Layout::Dual;
    dual.template = None;
    set.stills.push(dual);
    let mut frames: Vec<FrameInfo> = (0..30 * fps)
        .map(|_| {
            let mut f = frame(true);
            f.sims = vec![0.1, 0.1];
            f
        })
        .collect();
    for f in &mut frames[10 * fps..20 * fps] {
        f.layout = Layout::Dual;
    }
    // 雙框裡抖一下滿版（不到 1.5 秒）不切
    for f in &mut frames[14 * fps..14 * fps + 10] {
        f.layout = Layout::Full;
    }
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let got: Vec<(usize, usize, Option<usize>)> =
        manual_plan(&frames, &set, &seg, 5 * fps, 25 * fps, &[0, 1], &[])
            .iter()
            .map(|&(s, e, k, _)| (s / fps, e / fps, k))
            .collect();
    assert_eq!(
        got,
        vec![(5, 10, Some(0)), (10, 20, Some(1)), (20, 25, Some(0))]
    );
    // 只選了滿版圖：雙框那截的雙框靜圖畫面不像（0.1）→ 不自動挑，改用選的滿版圖
    let got: Vec<Option<usize>> = manual_plan(&frames, &set, &seg, 5 * fps, 25 * fps, &[0], &[])
        .iter()
        .map(|p| p.2)
        .collect();
    assert_eq!(got, vec![Some(0)]);
    // 雙框靜圖夠像（0.7）→ 雙框那截自動挑它
    for f in &mut frames[10 * fps..20 * fps] {
        f.sims = vec![0.1, 0.7];
    }
    let got: Vec<Option<usize>> = manual_plan(&frames, &set, &seg, 5 * fps, 25 * fps, &[0], &[])
        .iter()
        .map(|p| p.2)
        .collect();
    assert_eq!(got, vec![Some(0), Some(1), Some(0)]);
    // 都沒選、畫面也不像、附近沒有遮罩：手動指定的一定遮，用同版型最像的，標成「不太像」提醒確認
    let got: Vec<(Option<usize>, bool)> = manual_plan(&frames, &set, &seg, 0, 5 * fps, &[], &[])
        .iter()
        .map(|p| (p.2, p.3))
        .collect();
    assert_eq!(got, vec![(Some(0), true)]);
    // 12/02 第 4 段 29:50：前面 3 秒有自動遮罩（用滿版圖 0）→ 用它，不算「不太像」
    let near = [MaskSeg {
        start: 0,
        end: 2 * fps,
        layout: Layout::Full,
        still: 0,
        by_label: false,
        iou: 0.0,
        ai: false,
        note: None,
        rotate_pool: Vec::new(),
    }];
    let got: Vec<(Option<usize>, bool)> =
        manual_plan(&frames, &set, &seg, 5 * fps, 8 * fps, &[], &near)
            .iter()
            .map(|p| (p.2, p.3))
            .collect();
    assert_eq!(got, vec![(Some(0), false)]);
    // 都沒有雙框靜圖：雙框那截也用選的滿版圖（手動指定的時段一定遮）
    set.stills.truncate(1);
    let got: Vec<(usize, usize, Option<usize>)> =
        manual_plan(&frames, &set, &seg, 5 * fps, 25 * fps, &[0], &[])
            .iter()
            .map(|&(s, e, k, _)| (s / fps, e / fps, k))
            .collect();
    assert_eq!(got, vec![(5, 25, Some(0))]);
}

/// 12/02 第 6 段 0:26–0:40：Still024 只在其中 2 秒像到 1.00（平均不到 0.5），另一張平均比較高但哪裡都不像 → 用 024
#[test]
fn manual_mask_prefers_still_that_matches_somewhere() {
    let fps = FPS as usize;
    let mut set = one_still_set();
    let mut other = set.stills[0].clone();
    other.path = "/other.jpg".into();
    set.stills.push(other);
    let mut frames: Vec<FrameInfo> = (0..20 * fps)
        .map(|_| {
            let mut f = frame(true);
            f.sims = vec![0.45, 0.1];
            f
        })
        .collect();
    for f in &mut frames[8 * fps..10 * fps] {
        f.sims = vec![0.45, 0.98];
    }
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let got: Vec<(Option<usize>, bool)> =
        manual_plan(&frames, &set, &seg, 5 * fps, 15 * fps, &[], &[])
            .iter()
            .map(|p| (p.2, p.3))
            .collect();
    assert_eq!(got, vec![(Some(1), false)]);
    // 只像半秒：不算，照舊挑平均最像的（標成不太像）
    for f in &mut frames[8 * fps..10 * fps - fps / 2] {
        f.sims = vec![0.45, 0.1];
    }
    let got: Vec<(Option<usize>, bool)> =
        manual_plan(&frames, &set, &seg, 5 * fps, 15 * fps, &[], &[])
            .iter()
            .map(|p| (p.2, p.3))
            .collect();
    assert_eq!(got, vec![(Some(0), true)]);
}

/// 12/02 第 4 段 29:50–29:56 絕世戰神滿版特寫：截圖只有雙框小框，跟每張都不到 0.5，手動指定了還是沒遮。
/// 畫面讀得到同一個來源字 → 用那張小框圖拉成的滿版版本
#[test]
fn manual_mask_uses_still_with_same_label() {
    let fps = FPS as usize;
    let mut set = one_still_set();
    // 0：雙框小框圖（來源字樣板 0）；1：它自動拉成的滿版版本（自己沒有樣板）；2：別的素材的滿版圖（樣板 1）
    set.stills[0].layout = Layout::Dual;
    set.templates[0].layout = Layout::Dual;
    let mut big = set.stills[0].clone();
    big.layout = Layout::Full;
    big.template = None;
    big.from_box = true;
    let mut other = set.stills[0].clone();
    other.path = "/other.jpg".into();
    other.layout = Layout::Full;
    other.template = Some(1);
    set.stills.extend([big, other]);
    let mut t1 = set.templates[0].clone();
    t1.layout = Layout::Full;
    t1.stills = vec![2];
    set.templates.push(t1);
    let mut frames: Vec<FrameInfo> = (0..20 * fps)
        .map(|_| {
            let mut f = frame(true);
            f.sims = vec![0.0, 0.2, 0.3];
            f.tmpl = 0;
            f.iou = 0.8;
            f
        })
        .collect();
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let plan =
        |frames: &[FrameInfo], set: &StillSet, chosen: &[usize]| -> Vec<(Option<usize>, bool)> {
            manual_plan(frames, set, &seg, 5 * fps, 15 * fps, chosen, &[])
                .iter()
                .map(|p| (p.2, p.3))
                .collect()
        };
    // 沒選圖：別的素材比較像（0.3），但來源字一樣的是小框圖 → 用它拉大的版本
    assert_eq!(plan(&frames, &set, &[]), vec![(Some(1), false)]);
    // 選了小框圖（程式會連它拉大的版本一起選）：滿版這截用拉大的版本
    assert_eq!(plan(&frames, &set, &[0, 1]), vec![(Some(1), false)]);
    // 只有「翻攝 X」一行、分不出素材：來源字不算數，只好用最像的（標成不太像）
    set.templates[0].generic = true;
    assert_eq!(plan(&frames, &set, &[]), vec![(Some(2), true)]);
    set.templates[0].generic = false;
    // 讀不到來源字：同上
    for f in &mut frames {
        f.tmpl = -1;
    }
    assert_eq!(plan(&frames, &set, &[]), vec![(Some(2), true)]);
}

/// 11/06 第 1 段 12:47：AI 接上後面一個鏡頭後，再後面那個鏡頭要變成新的題目（呼叫端一輪一輪問到不再變）
#[test]
fn scene_extension_exposes_next_shot() {
    let set = one_still_set();
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..120 * fps).map(|_| frame(true)).collect();
    for k in [25, 31, 43] {
        frames[k * fps].cut_diff = 60.0;
    }
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let mut masks = vec![mask(10, 20, Layout::Full, 0)];
    let after = |m: &[MaskSeg], s: usize| {
        ai_candidates(&frames, &set, &seg, m)
            .into_iter()
            .find(|c| c.kind == AiKind::Scene && c.start == s * fps)
    };
    let c1 = after(&masks, 20).unwrap();
    assert_eq!(c1.end, 25 * fps);
    apply_ai(&frames, &mut masks, &c1);
    let c2 = after(&masks, 25).expect("接上之後，緊接的下一個鏡頭也要問");
    assert_eq!(c2.end, 31 * fps);
    apply_ai(&frames, &mut masks, &c2);
    assert_eq!((masks[0].start, masks[0].end), (10 * fps, 31 * fps));
}

/// 12/15 第 1 段 19:25：靜圖本身有兩行專屬來源字樣板，別段畫面湊巧相似 0.81、來源字完全沒對上 → 不直接誤遮
#[test]
fn labeled_still_requires_stronger_sim_or_label_match() {
    let mut set = one_still_set();
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..10 * fps)
        .map(|_| {
            let mut f = frame(true);
            f.sims = vec![0.0];
            f
        })
        .collect();
    for f in &mut frames[3 * fps..4 * fps] {
        f.sims = vec![0.81];
        f.tmpl = -1;
        f.iou = 0.17;
    }
    assert!(
        plan_masks(&frames, &set, (0, frames.len())).is_empty(),
        "有兩行來源字樣板的靜圖，0.81 且對不到來源字不可直接硬遮"
    );

    // 來源字對得上同一組（≥ SHOT_LABEL_IOU）→ 照常遮
    for f in &mut frames[3 * fps..4 * fps] {
        f.tmpl = 0;
        f.iou = SHOT_LABEL_IOU;
    }
    assert_eq!(plan_masks(&frames, &set, (0, frames.len())).len(), 1);

    // 沒來源字但畫面幾乎一模一樣（≥ SIM_NCC_WITH_LABEL）→ 照常遮
    for f in &mut frames[3 * fps..4 * fps] {
        f.tmpl = -1;
        f.iou = 0.0;
        f.sims = vec![SIM_NCC_WITH_LABEL];
    }
    assert_eq!(plan_masks(&frames, &set, (0, frames.len())).len(), 1);

    // 靜圖本身沒有來源字樣板（或只有一行通用字）→ 0.81 照舊遮
    for f in &mut frames[3 * fps..4 * fps] {
        f.sims = vec![0.81];
    }
    set.stills[0].template = None;
    assert_eq!(plan_masks(&frames, &set, (0, frames.len())).len(), 1);
}

/// 12/18 第 1 段 17:09：靜圖 #1 命中 0.999（7 格），靜圖 #0 全程沒命中（最高 0.72）卻靠整段平均分高搶走遮罩 → 只能從真的命中的靜圖裡挑
#[test]
fn sim_match_picks_only_from_hitting_stills() {
    let mut set = one_still_set();
    set.stills[0].template = None;
    let mut s1 = set.stills[0].clone();
    s1.name = "parking.jpg".into();
    s1.path = "/parking.jpg".into();
    set.stills.push(s1);
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..10 * fps)
        .map(|_| {
            let mut f = frame(true);
            // #0 整段都不算像（0.45），#1 平常只有 0.25
            f.sims = vec![0.45, 0.25];
            f
        })
        .collect();
    frames[2 * fps].cut_diff = 60.0;
    frames[7 * fps].cut_diff = 60.0;
    // 只有 #1 在其中 8 格真的命中（0.99），#0 從沒達標
    for f in &mut frames[4 * fps..4 * fps + 8] {
        f.sims = vec![0.70, 0.99];
    }
    let m = plan_masks(&frames, &set, (0, frames.len()));
    assert_eq!(m.len(), 1, "{m:?}");
    assert_eq!(
        m[0].still, 1,
        "沒達標（hits=0）的靜圖不可靠整段平均分搶走已命中靜圖"
    );
}

/// 12/18 第 1 段 17:55：無來源字的停車場遮罩切到有兩行來源字「翻攝網路／美國警察壓制嫌犯」的新鏡頭 → 不問 AI、不接
#[test]
fn unlabeled_mask_does_not_extend_into_two_line_labeled_shot() {
    let mut set = one_still_set();
    set.stills[0].template = None;
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..40 * fps).map(|_| frame(true)).collect();
    for k in [10, 20, 25] {
        frames[k * fps].cut_diff = 60.0;
    }
    // 20–25 秒是另一支帶兩行來源字的素材（92% 格讀得到兩行）
    for f in &mut frames[20 * fps..25 * fps] {
        f.label_lines = 2;
    }
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let masks = vec![mask(10, 20, Layout::Full, 0)];
    let scenes: Vec<(usize, usize)> = ai_candidates(&frames, &set, &seg, &masks)
        .into_iter()
        .filter(|c| c.kind == AiKind::Scene)
        .map(|c| (c.start / fps, c.end / fps))
        .collect();
    assert!(
        !scenes.contains(&(20, 25)),
        "應擋掉有兩行來源字的新鏡頭：{scenes:?}"
    );

    // 若原遮罩本身也有不少兩行來源字（只是截圖剛好沒拍到字）→ 不擋，照常問 AI
    for f in &mut frames[10 * fps..15 * fps] {
        f.label_lines = 2;
    }
    let scenes2: Vec<(usize, usize)> = ai_candidates(&frames, &set, &seg, &masks)
        .into_iter()
        .filter(|c| c.kind == AiKind::Scene)
        .map(|c| (c.start / fps, c.end / fps))
        .collect();
    assert!(
        scenes2.contains(&(20, 25)),
        "原遮罩本身有兩行來源字時照常問：{scenes2:?}"
    );
}

/// 12/18 第 1 段 16:12／16:53：兩邊靜圖都無來源字時，空檔不送右上角來源字比對（必定讀空字串、浪費額度）
#[test]
fn gap_without_label_skips_ocr_gap_candidate() {
    let mut set = one_still_set();
    set.stills[0].template = None;
    let fps = FPS as usize;
    let frames: Vec<FrameInfo> = (0..60 * fps).map(|_| frame(true)).collect();
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let masks = vec![mask(10, 20, Layout::Full, 0), mask(30, 40, Layout::Full, 0)];
    let gaps: Vec<_> = ai_candidates(&frames, &set, &seg, &masks)
        .into_iter()
        .filter(|c| c.kind == AiKind::Gap)
        .collect();
    assert!(
        gaps.is_empty(),
        "無來源字靜圖不應送 Gap 來源字比對：{gaps:?}"
    );
}

/// 12/18 第 1 段 16:53（5 格）／17:45（8 格）：兩段同版型遮罩間 ≤ MICRO_GAP_SECS 的短閃現直接補起來，≥ 1 秒有切鏡頭的不補
#[test]
fn micro_gap_between_same_layout_masks_is_bridged() {
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..40 * fps).map(|_| frame(true)).collect();
    let m1 = MaskSeg {
        start: 10 * fps,
        end: 20 * fps,
        layout: Layout::Full,
        still: 0,
        by_label: false,
        iou: 0.0,
        ai: true,
        note: None,
        rotate_pool: Vec::new(),
    };
    // 10 格縫＋有鏡頭切換（同靜圖 → 直接併成一段，12/18 電梯 0.33s）
    let m2 = MaskSeg {
        start: 20 * fps + 10,
        end: 25 * fps,
        still: 0,
        ..m1.clone()
    };
    // 12 格縫＋有鏡頭切換（不同靜圖 → 前段拉到後段起點，12/18 停車場 0.40s）
    let m3 = MaskSeg {
        start: 25 * fps + 12,
        end: 30 * fps,
        still: 1,
        ..m1.clone()
    };
    // 1.5 秒縫＋有鏡頭切換 → 不可補
    let m4 = MaskSeg {
        start: 31 * fps + fps / 2,
        end: 35 * fps,
        still: 1,
        ..m1.clone()
    };
    frames[m2.start].cut_diff = 60.0;
    frames[m3.start].cut_diff = 60.0;
    frames[m4.start].cut_diff = 60.0;
    let got = fill_micro_gaps(&frames, &[m1, m2, m3, m4]);
    assert_eq!(got.len(), 3, "{got:?}");
    assert_eq!(
        (got[0].start, got[0].end, got[0].still),
        (10 * fps, 25 * fps + 12, 0)
    );
    assert_eq!(
        (got[1].start, got[1].end, got[1].still),
        (25 * fps + 12, 30 * fps, 1)
    );
    assert_eq!((got[2].start, got[2].end), (31 * fps + fps / 2, 35 * fps));
}

/// 12/18 電梯開槍前 10 秒：遮罩前緊接的 1 秒模糊轉場被 AI 判不同（非棚內），再往外多看一顆清楚鏡頭確認同一支素材 → 連中間模糊過場一起補遮
#[test]
fn scene_peek_bridges_short_blur_transition_when_outer_shot_matches() {
    let mut set = one_still_set();
    set.stills[0].template = None;
    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..40 * fps).map(|_| frame(true)).collect();
    for k in [15, 19, 20, 25] {
        frames[k * fps].cut_diff = 60.0;
    }
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let mut masks = vec![mask(20, 25, Layout::Full, 0)];
    // 19–20 秒（1.0s ≤ SCENE_SKIP_BLUR_SECS）是模糊過場，被拒且非棚內
    let rejected = vec![(19 * fps, 20 * fps, Layout::Full, 0)];
    let peek = scene_peek_candidates(&frames, &set, &seg, &masks, &rejected);
    assert_eq!(peek.len(), 1, "{peek:?}");
    assert_eq!((peek[0].start, peek[0].end), (15 * fps, 19 * fps));
    // 若外面 15–19 秒確認同一支素材 → 連 19–20 秒的模糊過場一起補遮
    apply_ai(&frames, &mut masks, &peek[0]);
    assert_eq!((masks[0].start, masks[0].end), (15 * fps, 25 * fps));

    // 若被拒段超過 SCENE_SKIP_BLUR_SECS（2 秒）→ 不可跳過
    let masks2 = vec![mask(20, 25, Layout::Full, 0)];
    let too_long = vec![(18 * fps, 20 * fps, Layout::Full, 0)];
    assert!(scene_peek_candidates(&frames, &set, &seg, &masks2, &too_long).is_empty());

    // 若外面那顆有清楚兩行來源字（別支素材）→ 不可問、不可跳過
    for f in &mut frames[15 * fps..19 * fps] {
        f.label_lines = 2;
    }
    assert!(scene_peek_candidates(&frames, &set, &seg, &masks2, &rejected).is_empty());
}

/// 12/18 第 5 段：無來源字靜圖（如「美國警察OpenFire螞蜂窩02」）畫面剛好與電競酒店走廊相似度 ≥ 0.65，
/// 不可進灰色地帶（AiKind::Weak 只裁右上角比來源字，參考圖沒字會被 AI 幻覺誤遮）；
/// 但滿版有來源字靜圖的小框衍生版（from_full）仍可進灰色地帶。
#[test]
fn weak_candidate_skips_stills_without_specific_source_label() {
    let mut set = one_still_set();
    // 0: 有非通用來源字的滿版靜圖；1: 無來源字的滿版靜圖；2: 0 的小框衍生版；3: 1 的小框衍生版
    set.stills[0].path = "labeled.jpg".into();
    let mut unlabeled = set.stills[0].clone();
    unlabeled.name = "unlabeled.jpg".into();
    unlabeled.path = "unlabeled.jpg".into();
    unlabeled.template = None;
    let mut derived_labeled = set.stills[0].clone();
    derived_labeled.name = "labeled.jpg（小框）".into();
    derived_labeled.layout = Layout::Dual;
    derived_labeled.template = None;
    derived_labeled.from_full = true;
    let mut derived_unlabeled = unlabeled.clone();
    derived_unlabeled.name = "unlabeled.jpg（小框）".into();
    derived_unlabeled.layout = Layout::Dual;
    derived_unlabeled.from_full = true;
    set.stills.push(unlabeled);
    set.stills.push(derived_labeled);
    set.stills.push(derived_unlabeled);

    let fps = FPS as usize;
    let mut frames: Vec<FrameInfo> = (0..40 * fps)
        .map(|_| FrameInfo {
            program: true,
            layout: Layout::Full,
            luma: 100.0,
            cut_diff: 0.0,
            tmpl: -1,
            iou: 0.0,
            label_lines: 0,
            sims: vec![0.1, 0.1, 0.1, 0.1],
        })
        .collect();
    // 5–8 秒：無來源字滿版靜圖 sim = 0.72 → 不可產生灰色地帶
    for f in &mut frames[5 * fps..8 * fps] {
        f.sims[1] = 0.72;
    }
    // 15–18 秒：無來源字靜圖的小框衍生版 sim = 0.72 → 不可產生灰色地帶
    for f in &mut frames[15 * fps..18 * fps] {
        f.layout = Layout::Dual;
        f.sims[3] = 0.72;
    }
    // 25–28 秒：有來源字靜圖的小框衍生版 sim = 0.72 → 應產生灰色地帶
    for f in &mut frames[25 * fps..28 * fps] {
        f.layout = Layout::Dual;
        f.sims[2] = 0.72;
    }
    let seg = Segment {
        n: 5,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let cands: Vec<AiCandidate> = ai_candidates(&frames, &set, &seg, &[])
        .into_iter()
        .filter(|c| c.kind == AiKind::Weak)
        .collect();
    assert_eq!(cands.len(), 1, "{cands:?}");
    assert_eq!((cands[0].start, cands[0].end), (25 * fps, 28 * fps));
    assert_eq!(cands[0].stills, vec![2]);
}

/// 12/18 第 1 段：手動遮罩選多張無來源字的同版型靜圖，即使沒有來源字樣板也要照選擇順序輪播
#[test]
fn manual_mask_rotates_chosen_same_layout_stills_without_source_labels() {
    let mut set = one_still_set();
    set.stills[0].template = None;
    set.stills[0].name = "a.jpg".into();
    for name in ["b.jpg", "c.jpg", "d.jpg"] {
        let mut s = set.stills[0].clone();
        s.name = name.into();
        s.template = None;
        set.stills.push(s);
    }
    let mut dual = set.stills[0].clone();
    dual.name = "dual.jpg".into();
    dual.layout = Layout::Dual;
    set.stills.push(dual);

    // 選了 3 張滿版（照 2 → 0 → 3 順序，混進重複與雙框）：抽出滿版輪播池維持原順序且去重
    let chosen = [2, 0, 4, 2, 3];
    let pool = manual_rotate_pool(&set, &chosen, Layout::Full);
    assert_eq!(pool, vec![2, 0, 3]);

    let fps = FPS as usize;
    let mut masks = Vec::new();
    apply_manual_pool(&mut masks, 0, 29 * fps, 0, Layout::Full, pool);
    assert_eq!(masks.len(), 1);
    assert_eq!(masks[0].still, 2, "從使用者選的第一張開始輪播");

    // 每 7 秒換一張（29 秒 → 0–7、7–14、14–21、21–29）：2 → 0 → 3 → 2
    let turns = rotate_mask(&set, &masks[0], 7.0);
    assert_eq!(
        turns.iter().map(|t| t.still).collect::<Vec<_>>(),
        vec![2, 0, 3, 2]
    );
    assert!(turns.windows(2).all(|w| w[0].end == w[1].start));
    assert_eq!(turns.last().unwrap().end, 29 * fps);

    // 輪播秒數設 0 時不輪播
    assert_eq!(rotate_mask(&set, &masks[0], 0.0).len(), 1);

    // 報告也要列出輪播張數與換圖次數
    let seg = Segment {
        n: 1,
        pieces: vec![(0, 30 * fps)],
        start_ok: true,
        end_ok: true,
    };
    let report = report_segments(&[(seg, masks)], &set, 7.0);
    assert!(report.contains("輪播 3 張、換 3 次"), "{report}");
    assert!(report.contains("輪播：a.jpg"), "{report}");
    assert!(report.contains("輪播：d.jpg"), "{report}");
}

/// 手動遮罩選取靜圖資料夾外的圖片：掛進滿版＋小框雙版本後，滿版／雙框都直接用選的圖且蓋過原自動遮罩、不干擾原自動比對。
#[test]
fn external_manual_stills_override_auto_masks_in_both_layouts_and_rotate() {
    let fps = FPS as usize;
    let mut set = one_still_set();
    let orig_count = set.stills.len();
    let ext1 = set.push_manual_still_with_layout(
        "ext01.jpg".into(),
        r"\\server\share\ext01.jpg".into(),
        Layout::Full,
    );
    let ext2 = set.push_manual_still_with_layout(
        "ext02.jpg".into(),
        r"\\server\share\ext02.jpg".into(),
        Layout::Full,
    );
    assert_eq!(set.stills.len(), orig_count + 4);
    assert_eq!(set.stills[ext1[0]].file_layout(), Layout::Full);
    assert_eq!(set.stills[ext1[1]].file_layout(), Layout::Full);
    assert_eq!(set.stills[ext1[1]].layout, Layout::Dual);

    let chosen = vec![ext1[0], ext1[1], ext2[0], ext2[1]];
    // 畫面 0..10s 滿版、10..20s 雙框，且自動遮罩（index 0）在整段都有高相似度 0.9
    let mut frames: Vec<FrameInfo> = (0..20 * fps)
        .map(|i| {
            let mut f = frame(true);
            f.layout = if i < 10 * fps {
                Layout::Full
            } else {
                Layout::Dual
            };
            f.sims = vec![0.9]; // 不含外部圖索引，應安全回 0.0
            f
        })
        .collect();
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let mut masks = vec![MaskSeg {
        start: 0,
        end: 20 * fps,
        layout: Layout::Full,
        still: 0,
        by_label: false,
        iou: 0.0,
        ai: false,
        note: None,
        rotate_pool: Vec::new(),
    }];

    // 手動指定 4..16s 用外部圖 ext01 + ext02：滿版與雙框兩截都必須用外部圖，不可退回 index 0
    let parts = manual_plan(&frames, &set, &seg, 4 * fps, 16 * fps, &chosen, &masks);
    assert_eq!(parts.len(), 2);
    for (s, e, k, guess) in parts {
        let k = k.expect("應選到外部手動圖");
        assert!(!guess);
        assert!(chosen.contains(&k), "不可退回自動靜圖，got {k}");
        let st = &set.stills[k];
        let pool = manual_rotate_pool(&set, &chosen, st.layout);
        assert_eq!(pool.len(), 2);
        apply_manual_pool(&mut masks, s, e, k, st.layout, pool);
    }

    // 原 0..20s 自動遮罩被切剩頭 0..4s 與尾 16..20s，中間 4..10s 與 10..16s 改由外部兩張圖輪播
    let summary: Vec<(usize, usize, usize, usize)> = masks
        .iter()
        .map(|m| (m.start / fps, m.end / fps, m.still, m.rotate_pool.len()))
        .collect();
    assert_eq!(
        summary,
        vec![
            (0, 4, 0, 0),
            (4, 10, ext1[0], 2),
            (10, 16, ext1[1], 2),
            (16, 20, 0, 0),
        ]
    );
    // 旋轉展開後不會 panic，且 4..10s 會在 ext01 / ext02 間輪播
    let rotated = rotate_masks(&set, 1, &masks, 3.0);
    let ext_turns: Vec<&str> = rotated
        .iter()
        .filter(|m| m.start >= 4 * fps && m.end <= 10 * fps)
        .map(|m| set.stills[m.still].name.as_str())
        .collect();
    assert_eq!(ext_turns, vec!["ext01.jpg", "ext02.jpg"]);
    let _ = frames.pop();
}

/// 12/28 第 4 段 M15：單行通用字（「翻攝 X」）或無來源字的非衍生靜圖，遇明確兩行來源字畫面且 sim < 0.90 不可硬遮
#[test]
fn generic_or_unlabeled_full_still_does_not_hit_two_line_label_below_strong_ncc() {
    let mut set = one_still_set();
    set.templates[0].generic = true;

    let mut f = frame(true);
    f.tmpl = 0;
    f.iou = 0.29;
    f.label_lines = 2;
    f.sims = vec![0.849];
    assert!(
        !sim_hit_still(&f, &set, 0),
        "單行通用字靜圖遇兩行來源字且 sim=0.849 不可命中"
    );

    f.sims = vec![0.91];
    assert!(sim_hit_still(&f, &set, 0), "sim >= 0.90 仍可命中");

    f.sims = vec![0.849];
    f.label_lines = 1;
    assert!(sim_hit_still(&f, &set, 0), "無兩行來源字時照常命中");

    // 無來源字靜圖同樣不可在 0.80–0.89 壓過明確兩行來源字
    set.stills[0].template = None;
    f.label_lines = 2;
    assert!(!sim_hit_still(&f, &set, 0));
    f.sims = vec![0.91];
    assert!(sim_hit_still(&f, &set, 0));
}

/// 12/28 第 4 段：單行通用字靜圖即使同一張（m1.still == m2.still），也不可產生只看右上角的 Gap 候選
#[test]
fn gap_candidate_skips_generic_single_line_still() {
    let fps = FPS as usize;
    let mut set = one_still_set();
    set.templates[0].generic = true;
    let frames = vec![frame(true); 20 * fps];
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let masks = vec![
        MaskSeg {
            start: fps,
            end: 5 * fps,
            layout: Layout::Full,
            still: 0,
            by_label: false,
            iou: 0.0,
            ai: false,
            note: None,
            rotate_pool: Vec::new(),
        },
        MaskSeg {
            start: 12 * fps,
            end: 16 * fps,
            layout: Layout::Full,
            still: 0,
            by_label: false,
            iou: 0.0,
            ai: false,
            note: None,
            rotate_pool: Vec::new(),
        },
    ];
    let cands = ai_candidates(&frames, &set, &seg, &masks);
    assert!(
        cands.iter().all(|c| c.kind != AiKind::Gap),
        "單行通用字靜圖不應產生 Gap 候選：{cands:?}"
    );
}

/// 12/28 第 3 段 E16：Weak 來源字必須具備 label_lines >= 2，避免單行新聞標題以低 IoU 狂觸發 AI
#[test]
fn weak_label_requires_two_lines() {
    let fps = FPS as usize;
    let set = one_still_set();
    let mut frames = vec![frame(true); 10 * fps];
    for f in &mut frames[2 * fps..7 * fps] {
        f.tmpl = 0;
        f.iou = 0.25;
        f.label_lines = 1;
    }
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let cands = ai_candidates(&frames, &set, &seg, &[]);
    assert!(
        cands.iter().all(|c| c.kind != AiKind::Weak),
        "單行字不應觸發 Weak：{cands:?}"
    );
    for f in &mut frames[2 * fps..7 * fps] {
        f.label_lines = 2;
    }
    let cands2 = ai_candidates(&frames, &set, &seg, &[]);
    assert!(cands2.iter().any(|c| c.kind == AiKind::Weak));
}

/// 12/28 第 4 段 M11：Weak 區段遇硬切鏡頭需切開，不可把短於 AI_WEAK_MIN_SECS 的尾段（外灘倒數）吞進同一候選
#[test]
fn weak_candidate_splits_at_hard_cut() {
    let fps = FPS as usize;
    let set = one_still_set();
    let mut frames = vec![frame(true); 10 * fps];
    for f in &mut frames[fps..6 * fps] {
        f.tmpl = 0;
        f.iou = 0.25;
        f.label_lines = 2;
    }
    // 4.8 秒處硬切（前段 3.8s >= 2.0s 保留；尾段 1.2s < 2.0s 不吞入）
    let cut_at = 4 * fps + (0.8 * FPS) as usize;
    frames[cut_at].cut_diff = 55.5;
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let cands = ai_candidates(&frames, &set, &seg, &[]);
    let weak: Vec<_> = cands
        .into_iter()
        .filter(|c| c.kind == AiKind::Weak)
        .collect();
    assert_eq!(weak.len(), 1, "{weak:?}");
    assert_eq!((weak[0].start, weak[0].end), (fps, cut_at));
}

/// 12/28 第 4 段 E19/E20：單行通用字遮罩（本身幾乎無兩行字）緊接兩行來源字鏡頭時，不應產生 Scene 候選
#[test]
fn scene_skips_two_line_neighbor_for_generic_single_line_still() {
    let fps = FPS as usize;
    let mut set = one_still_set();
    set.templates[0].generic = true;
    let mut frames = vec![frame(true); 15 * fps];
    for f in &mut frames[fps..5 * fps] {
        f.label_lines = 1;
    }
    for f in &mut frames[5 * fps..10 * fps] {
        f.label_lines = 2;
    }
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let masks = vec![MaskSeg {
        start: fps,
        end: 5 * fps,
        layout: Layout::Full,
        still: 0,
        by_label: false,
        iou: 0.0,
        ai: false,
        note: None,
        rotate_pool: Vec::new(),
    }];
    let cands = ai_candidates(&frames, &set, &seg, &masks);
    assert!(
        cands
            .iter()
            .all(|c| !(c.kind == AiKind::Scene && c.start == 5 * fps)),
        "單行通用字遮罩不應往兩行來源字相鄰鏡頭送 Scene：{cands:?}"
    );
}

/// 12/28 第 4 段 M11：cut_diff 夠大但 0.3 秒後亮度回彈（會被 is_shot_cut 誤判閃光）時，Weak 仍須在硬切處切開
#[test]
fn weak_candidate_splits_even_when_flash_suppression_fires() {
    let fps = FPS as usize;
    let set = one_still_set();
    let mut frames = vec![frame(true); 10 * fps];
    for f in &mut frames {
        f.luma = 86.0;
    }
    for f in &mut frames[fps..6 * fps] {
        f.tmpl = 0;
        f.iou = 0.25;
        f.label_lines = 2;
    }
    let cut_at = 4 * fps + (0.8 * FPS) as usize;
    frames[cut_at].cut_diff = 55.5;
    for f in &mut frames[cut_at..cut_at + 10] {
        f.luma = 41.5; // 實際 12/28 M11 型態：硬切進暗場約 0.33 秒（10 格）
    }
    for f in &mut frames[cut_at + 10..cut_at + 20] {
        f.luma = 80.0; // 0.33 秒後回亮到原本附近，is_shot_cut 會壓成閃光
    }
    assert!(
        !is_shot_cut(&frames, cut_at),
        "前置確認：is_shot_cut 確實將此處壓成閃光"
    );
    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let weak: Vec<_> = ai_candidates(&frames, &set, &seg, &[])
        .into_iter()
        .filter(|c| c.kind == AiKind::Weak)
        .collect();
    assert_eq!(weak.len(), 1, "{weak:?}");
    assert_eq!((weak[0].start, weak[0].end), (fps, cut_at));
}

/// 12/28 第 4 段 1798462083026.jpg（1720×1075 裁切截圖）：標記 non_1080p，且 sim=0.81 短鏡頭優先於大量低 IoU 雜訊不被擠掉
#[test]
fn non_1080p_still_high_sim_candidate_beats_weak_limit() {
    let fps = FPS as usize;
    let img_1080 = image::RgbImage::new(crate::autocut::W, crate::autocut::H);
    let img_crop = image::RgbImage::new(1720, 1075);
    let mut set = StillSet::build(vec![
        ("a_full.jpg".into(), "/a_full.jpg".into(), img_1080),
        ("b_crop.jpg".into(), "/b_crop.jpg".into(), img_crop),
    ]);
    // 模擬兩張都有具體兩行來源字樣板
    let tmpl = super::super::stills::Template {
        layout: Layout::Full,
        mask: super::super::frame::Mask::from_fn(20, 20, |_, _| 255.0),
        stills: vec![0, 1],
        generic: false,
        split: Some(10),
    };
    set.templates = vec![tmpl];
    set.stills[0].template = Some(0);
    set.stills[1].template = Some(0);
    assert!(!set.stills[0].non_1080p);
    assert!(set.stills[1].non_1080p);

    let mut frames: Vec<FrameInfo> = (0..220 * fps)
        .map(|_| FrameInfo {
            program: true,
            layout: Layout::Full,
            luma: 100.0,
            cut_diff: 0.0,
            tmpl: -1,
            iou: 0.0,
            label_lines: 0,
            sims: vec![0.1; set.stills.len()],
        })
        .collect();
    // 前面塞滿 20 段低 IoU 兩行雜訊（超過 AI_MAX_WEAK_PER_SEGMENT = 12）
    for k in 0..20 {
        for f in &mut frames[k * 6 * fps..(k * 6 + 3) * fps] {
            f.tmpl = 0;
            f.iou = 0.25;
            f.label_lines = 2;
        }
    }
    // 後段出現 1.8 秒（< 2.0s）的非 1080p 截圖高相似 0.81 命中
    let target_s = 180 * fps;
    let target_e = 181 * fps + (0.8 * FPS) as usize;
    for f in &mut frames[target_s..target_e] {
        f.sims[1] = 0.81;
    }
    let seg = Segment {
        n: 4,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let weak: Vec<_> = ai_candidates(&frames, &set, &seg, &[])
        .into_iter()
        .filter(|c| c.kind == AiKind::Weak)
        .collect();
    assert_eq!(weak.len(), AI_MAX_WEAK_PER_SEGMENT);
    assert!(
        weak.iter()
            .any(|c| c.start == target_s && c.end == target_e && c.stills.contains(&1)),
        "高相似非 1080p 候選不應被低 IoU 雜訊擠掉：{weak:?}"
    );
}

/// 瞬間 3 格相機閃光（亮度跳升後 3 格回彈）不應把 3.5 秒短灰色地帶切碎而漏遮
#[test]
fn weak_preserves_short_clip_with_brief_camera_flash() {
    let fps = FPS as usize;
    let mut set = one_still_set();
    let tmpl = super::super::stills::Template {
        layout: Layout::Full,
        mask: super::super::frame::Mask::from_fn(20, 20, |_, _| 255.0),
        stills: vec![0],
        generic: false,
        split: Some(10),
    };
    set.templates = vec![tmpl];
    set.stills[0].template = Some(0);

    let total = 10 * fps;
    let mut frames: Vec<FrameInfo> = (0..total)
        .map(|_| FrameInfo {
            program: true,
            layout: Layout::Full,
            luma: 80.0,
            cut_diff: 0.0,
            tmpl: -1,
            iou: 0.0,
            label_lines: 0,
            sims: vec![0.1],
        })
        .collect();
    // 1.0s–4.5s 共 3.5 秒的灰色地帶，中間在 2.6s 出現 3 格相機閃光（luma 80 -> 200 -> 80）
    let s = fps;
    let e = fps + (3.5 * FPS) as usize;
    for f in &mut frames[s..e] {
        f.tmpl = 0;
        f.iou = 0.30;
        f.label_lines = 2;
    }
    let flash_s = fps + (1.6 * FPS) as usize;
    for f in &mut frames[flash_s..flash_s + 3] {
        f.luma = 200.0;
    }
    frames[flash_s].cut_diff = 55.0;
    frames[flash_s + 3].cut_diff = 55.0;

    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let weak: Vec<_> = ai_candidates(&frames, &set, &seg, &[])
        .into_iter()
        .filter(|c| c.kind == AiKind::Weak)
        .collect();
    assert_eq!(weak.len(), 1, "短暫閃光不應切碎 3.5s 灰色地帶：{weak:?}");
    assert_eq!((weak[0].start, weak[0].end), (s, e));
}

/// 12/28 M11 型態：硬切進暗場持續 9 格（≈0.3 秒）後才放煙火亮起，仍應視為真正換鏡頭並切開
#[test]
fn weak_splits_dark_scene_cut_before_brightening() {
    let fps = FPS as usize;
    let mut set = one_still_set();
    let tmpl = super::super::stills::Template {
        layout: Layout::Full,
        mask: super::super::frame::Mask::from_fn(20, 20, |_, _| 255.0),
        stills: vec![0],
        generic: false,
        split: Some(10),
    };
    set.templates = vec![tmpl];
    set.stills[0].template = Some(0);

    let total = 10 * fps;
    let mut frames: Vec<FrameInfo> = (0..total)
        .map(|_| FrameInfo {
            program: true,
            layout: Layout::Full,
            luma: 86.0,
            cut_diff: 0.0,
            tmpl: -1,
            iou: 0.0,
            label_lines: 0,
            sims: vec![0.1],
        })
        .collect();
    // 1.0s–6.0s 連續灰色地帶；在 3.5s 硬切進暗場（41.0）9 格，之後亮回 74.0（差 < FLASH_LUMA/2）
    let s = fps;
    let cut_at = fps + (2.5 * FPS) as usize;
    let e = 6 * fps;
    for f in &mut frames[s..e] {
        f.tmpl = 0;
        f.iou = 0.30;
        f.label_lines = 2;
    }
    frames[cut_at].cut_diff = 55.5;
    for f in &mut frames[cut_at..cut_at + 9] {
        f.luma = 41.0;
    }
    for f in &mut frames[cut_at + 9..e] {
        f.luma = 74.0;
    }

    let seg = Segment {
        n: 1,
        pieces: vec![(0, frames.len())],
        start_ok: true,
        end_ok: true,
    };
    let weak: Vec<_> = ai_candidates(&frames, &set, &seg, &[])
        .into_iter()
        .filter(|c| c.kind == AiKind::Weak)
        .collect();
    assert_eq!(weak.len(), 2, "暗場 9 格後亮起的真換鏡應確實切開：{weak:?}");
    assert_eq!((weak[0].start, weak[0].end), (s, cut_at));
    assert_eq!((weak[1].start, weak[1].end), (cut_at, e));
}

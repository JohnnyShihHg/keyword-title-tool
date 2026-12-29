use crate::parse::{hashtags, parse_segment, KEYWORDS_HEADING};
use crate::settings::Settings;
use crate::timecode::{self, Timecode};
use serde::{Deserialize, Serialize};

/// 平常一集的段數：檔名和檔頭的「關鍵標題1-6」、檔頭至少列出串一～串六都照這個。
pub const SEGMENT_COUNT: usize = 6;
/// 最多幾段：有些天會多一段（第七段），留到十段（「一段」～「十段」都認得）；
/// 匯入時檔案裡寫錯的大段號（Part99）也不會撐出一堆空段。
pub const MAX_SEGMENTS: usize = 10;
const DIVIDER: &str = "=======";

/// 段號的中文：1 → 一、7 → 七、10 → 十、12 → 十二。
pub fn segment_name(n: usize) -> String {
    const DIGITS: [&str; 10] = ["", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
    match n {
        1..=9 => DIGITS[n].to_string(),
        10..=99 => format!(
            "{}十{}",
            if n < 20 { "" } else { DIGITS[n / 10] },
            DIGITS[n % 10]
        ),
        _ => n.to_string(),
    }
}

/// 「一～十」的中文數字（一、十、十一、二十、二十三）→ 數字。
fn chinese_number(t: &str) -> Option<usize> {
    let d = |c: char| {
        "一二三四五六七八九"
            .chars()
            .position(|x| x == c)
            .map(|i| i + 1)
    };
    match t.chars().collect::<Vec<_>>().as_slice() {
        ['十'] => Some(10),
        [a] => d(*a),
        ['十', b] => Some(10 + d(*b)?),
        [a, '十'] => Some(d(*a)? * 10),
        [a, '十', b] => Some(d(*a)? * 10 + d(*b)?),
        _ => None,
    }
}

/// 開頭的段號（`7`、`７`、`七`、`十`）→ (段號, 後面剩下的字)。段號要在 1～[`MAX_SEGMENTS`]。
pub fn parse_segment_number(s: &str) -> Option<(usize, &str)> {
    let digit = |c: char| {
        c.to_digit(10)
            .or_else(|| ('０'..='９').contains(&c).then(|| c as u32 - '０' as u32))
    };
    let end_of = |keep: &dyn Fn(char) -> bool| {
        s.char_indices()
            .find(|(_, c)| !keep(*c))
            .map_or(s.len(), |(i, _)| i)
    };
    let digits_end = end_of(&|c| digit(c).is_some());
    let (n, end) = if digits_end > 0 {
        let n = s[..digits_end].chars().try_fold(0usize, |acc, c| {
            acc.checked_mul(10)?.checked_add(digit(c)? as usize)
        })?;
        (n, digits_end)
    } else {
        let end = end_of(&|c| "一二三四五六七八九十".contains(c));
        (chinese_number(&s[..end])?, end)
    };
    (1..=MAX_SEGMENTS).contains(&n).then(|| (n, &s[end..]))
}

/// 「第七段」「第7段」→ 7（整行就是段號標註才算）
pub fn segment_label(line: &str) -> Option<usize> {
    let t = line.trim().strip_prefix('第')?.strip_suffix('段')?;
    parse_segment_number(t)
        .filter(|(_, rest)| rest.is_empty())
        .map(|(n, _)| n)
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SegmentInput {
    pub text: String,
    pub time: String,
    /// 這段上傳後的 YouTube 連結，填在檔頭「串一」後面。
    #[serde(default)]
    pub link: String,
    /// 這段的製作人，空格、逗號、頓號分隔都可以；接在標題行的主持人後面。
    #[serde(default)]
    pub producer: String,
}

/// `林廷輝, 王小明、陳大文` → `["林廷輝", "王小明", "陳大文"]`；跟主持人同名的、重複的拿掉。
pub fn producer_names(raw: &str, host: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for n in raw.split(|c: char| c.is_whitespace() || ",，、;；/／".contains(c)) {
        let n = n.trim();
        if !n.is_empty() && n != host.trim() && !names.iter().any(|m| m == n) {
            names.push(n.to_string());
        }
    }
    names
}

/// 主持人＋製作人：`張炤和` 或 `張炤和 林廷輝`
fn credits(host: &str, producer: &str) -> String {
    let names = producer_names(producer, host);
    if names.is_empty() {
        host.to_string()
    } else {
        format!("{host} {}", names.join(" "))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DocumentInput {
    /// `20261014`
    pub date: String,
    pub segments: Vec<SegmentInput>,
    /// 全集的 YouTube 連結，填在檔頭「全集」後面。
    #[serde(default)]
    pub full_link: String,
    #[serde(default)]
    pub settings: Settings,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Warning {
    /// 1 起算的段號；None 表示整份文件的問題。
    pub segment: Option<usize>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Rendered {
    /// 換行為 `\n`；存檔時再轉 CRLF（見 [`to_crlf`]）。
    pub text: String,
    pub warnings: Vec<Warning>,
    /// 每段解析出的時間，回填輸入框用（`00:27:08`）；空白或格式錯誤為 None。
    pub times: Vec<Option<String>>,
    /// 有內容的段落與它的 YouTube 標題行，給影片頁的檔名下拉選單用。
    pub parts: Vec<PartSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PartSummary {
    pub number: usize,
    /// `段標題【關鍵時刻】20261016-1張炤和`
    pub title_line: String,
}

/// 輸出檔名：`20261014關鍵標題1-6.txt`。有第七段的日子也一樣：共用資料夾靠這個名字找當天的檔案，
/// 名字跟著段數變的話，別台電腦就找不到了。
pub fn file_name(date: &str) -> String {
    format!("{}關鍵標題1-{SEGMENT_COUNT}.txt", date.trim())
}

/// 範本是 Windows 記事本存的，換行為 CRLF。
pub fn to_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// 章節秒數無條件進位時的浮點誤差容忍（與前端 `Math.ceil(sec - 1e-6)` 一致）
const CHAPTER_CEIL_EPS: f64 = 1e-6;

/// 把段落實際出現的秒數無條件進位成半形 `HH:MM:SS`（與影片頁「填入章節時間」一致）。
pub fn format_chapter_timecode(visible_at_secs: f64) -> String {
    let secs = if visible_at_secs.is_finite() {
        (visible_at_secs - CHAPTER_CEIL_EPS).ceil().max(0.0) as u32
    } else {
        0
    };
    Timecode {
        total_seconds: secs,
    }
    .to_halfwidth()
}

/// 在沒有本機 `settings.json` 時，依既有 txt 檔的版型線索調整格式開關，避免回寫章節時間時改掉原格式。
pub fn infer_script_settings(raw_txt: &str, base: &Settings) -> Settings {
    let mut s = base.clone();
    let clean = raw_txt.trim_start_matches('\u{feff}');
    if !clean.contains(&format!("關鍵標題1-{SEGMENT_COUNT}")) {
        s.show_header = false;
    }
    let before_full = clean.split("\n全集").next().unwrap_or(clean);
    if before_full
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("open"))
    {
        s.label_segments = false;
    }
    if let Some(full_part) = clean.split("\n全集").nth(1) {
        if full_part.contains("（") && full_part.contains("Part1") {
            s.halfwidth_timestamps = false;
        }
    }
    let norm = clean.replace("\r\n", "\n");
    if norm.contains("\n1.\n") || norm.contains("\n\n1.\n") {
        s.number_line = true;
    }
    s
}

/// 章節時間回寫文稿的結果。
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedChapters {
    pub rendered_text: String,
    pub entries: Vec<(usize, String)>,
    pub changed: bool,
    pub warnings: Vec<Warning>,
}

/// 匯入既有文稿、更新指定段落的章節時間後重新排版，完整保留各段內文、連結、製作人與全集連結。
pub fn apply_chapters_to_script(
    raw_txt: &str,
    chapters: &[(usize, f64)],
    settings: &Settings,
    fallback_date: &str,
) -> Result<AppliedChapters, String> {
    let clean_raw = raw_txt.trim_start_matches('\u{feff}');
    let mut imported = crate::import::import(clean_raw, settings);
    if imported.segments.iter().all(|s| s.text.is_empty()) {
        return Err("文稿內找不到任何段落標題，請確認這是本工具匯出的 txt".into());
    }
    let mut entries = Vec::new();
    for &(n, sec) in chapters {
        if n >= 1 && n <= imported.segments.len() {
            let formatted = format_chapter_timecode(sec);
            imported.segments[n - 1].time = formatted.clone();
            entries.push((n, formatted));
        }
    }
    let date = if imported.date.trim().is_empty() {
        fallback_date.trim().to_string()
    } else {
        imported.date
    };
    let segments = imported
        .segments
        .into_iter()
        .map(|seg| SegmentInput {
            text: seg.text,
            time: seg.time,
            link: seg.link,
            producer: seg.producer,
        })
        .collect();
    let doc = DocumentInput {
        date,
        segments,
        full_link: imported.full_link,
        settings: settings.clone(),
    };
    let rendered = render(&doc);
    let changed = to_crlf(&rendered.text) != to_crlf(clean_raw);
    Ok(AppliedChapters {
        rendered_text: rendered.text,
        entries,
        changed,
        warnings: rendered.warnings,
    })
}

struct Part {
    number: usize,
    title: String,
    lines: Vec<String>,
    time: Option<Timecode>,
    /// 主持人＋製作人
    credits: String,
}

/// 依範本排出整份文稿。空的段落直接略過——稿子是分批進來的，
/// 沒填的段就是還沒拿到，不算錯誤。
pub fn render(doc: &DocumentInput) -> Rendered {
    let date = doc.date.trim();
    let mut warnings = Vec::new();
    let mut parts = Vec::new();
    let mut times = Vec::new();

    if date.len() != 8 || !date.chars().all(|c| c.is_ascii_digit()) {
        warnings.push(Warning {
            segment: None,
            message: format!("日期應為 8 位數字（例如 20261014），目前是「{date}」"),
        });
    }

    for (i, seg) in doc.segments.iter().take(MAX_SEGMENTS).enumerate() {
        let number = i + 1;
        let warn = |message: String| Warning {
            segment: Some(number),
            message,
        };

        let time = match timecode::parse(&seg.time) {
            Ok(t) => t,
            Err(e) => {
                warnings.push(warn(e));
                None
            }
        };
        times.push(time.map(Timecode::to_halfwidth));

        let parsed = parse_segment(&seg.text, doc.settings.max_speaker_chars);
        for line in &parsed.odd_quote_lines {
            warnings.push(warn(format!("引號數量為單數，請確認「」配對：{line}")));
        }
        let Some(title) = parsed.title else {
            continue;
        };

        // 第一段固定從片頭開始，沒填時間就當 00:00:00。
        let time = if time.is_none() && number == 1 && seg.time.trim().is_empty() {
            Some(Timecode { total_seconds: 0 })
        } else {
            time
        };
        if time.is_none() && seg.time.trim().is_empty() {
            warnings.push(warn("還沒填時間點".to_string()));
        }

        parts.push(Part {
            number,
            title,
            lines: parsed.lines,
            time,
            credits: credits(&doc.settings.host, &seg.producer),
        });
    }

    for pair in parts.windows(2) {
        if let (Some(a), Some(b)) = (pair[0].time, pair[1].time) {
            if b <= a {
                warnings.push(Warning {
                    segment: Some(pair[1].number),
                    message: format!(
                        "時間點 {} 沒有晚於第{}段的 {}",
                        b.to_halfwidth(),
                        pair[0].number,
                        a.to_halfwidth()
                    ),
                });
            }
        }
    }

    let summaries = parts
        .iter()
        .map(|p| PartSummary {
            number: p.number,
            title_line: title_line(p, date, &doc.settings),
        })
        .collect();

    Rendered {
        text: layout(date, &parts, doc),
        warnings,
        times,
        parts: summaries,
    }
}

fn title_line(p: &Part, date: &str, settings: &Settings) -> String {
    format!(
        "{}{}{date}-{}{}",
        p.title, settings.program_tag, p.number, p.credits
    )
}

fn layout(date: &str, parts: &[Part], doc: &DocumentInput) -> String {
    let settings = &doc.settings;
    let Settings {
        program_tag: tag, ..
    } = settings;
    let mut out: Vec<String> = Vec::new();

    // 檔頭：日期標題、串一～串六（多加了第七段就列到串七）、全集，後面接各自的 YouTube 連結（範本留一個空格給連結）。
    // 日期標題固定「1-6」，跟檔名一致（見 [`file_name`]）。
    if settings.show_header {
        out.push(format!("{date}關鍵標題1-{SEGMENT_COUNT}"));
        out.push(String::new());
        for i in 0..doc.segments.len().clamp(SEGMENT_COUNT, MAX_SEGMENTS) {
            let link = doc.segments.get(i).map_or("", |s| s.link.trim());
            out.push(format!("串{} {link}", segment_name(i + 1)));
        }
        out.push(String::new());
        out.push(format!("全集 {}", doc.full_link.trim()));
        out.push(DIVIDER.to_string());
        out.push(String::new());
    }
    // 範本第一段開頭是 open；開啟段號標註時改成「第一段」，之後每段在 ======= 下一行接「第N段」。
    if !settings.label_segments {
        out.push("open".to_string());
    }

    for p in parts {
        if settings.label_segments {
            out.push(format!("第{}段", segment_name(p.number)));
        }
        out.push(String::new());
        out.push(title_line(p, date, settings));
        out.push(String::new());
        if settings.number_line {
            out.push(String::new());
            out.push(format!("{}.", p.number));
        }
        out.extend(p.lines.iter().cloned());
        // 後臺關鍵字：這段 #關鍵字 換成 `,川普 ,馬斯克`（YouTube 後台「標記」用）
        let keywords: Vec<String> = p.lines.iter().flat_map(|l| hashtags(l)).collect();
        if !keywords.is_empty() {
            out.push(String::new());
            out.push(KEYWORDS_HEADING.to_string());
            out.push(
                keywords
                    .iter()
                    .map(|k| format!(",{k}"))
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
        out.push(String::new());
        out.push(DIVIDER.to_string());
    }

    out.push("全集".to_string());
    for p in parts {
        // YouTube 只認半形時間（00:27:08）才能點擊跳轉；前面緊貼全形括號也可能認不出來，
        // 所以括號一起用半形。關掉設定就回到範本的全形寫法。
        let time_part = if settings.halfwidth_timestamps {
            let time = p
                .time
                .map(Timecode::to_halfwidth)
                .unwrap_or_else(|| "--:--:--".to_string());
            format!("({time})")
        } else {
            let time = p
                .time
                .map(Timecode::to_fullwidth)
                .unwrap_or_else(|| "--：--：--".to_string());
            format!("（{time}）")
        };
        out.push(String::new());
        out.push(format!(
            // 半形「-」，和各段標題一致；全形「－」字身自帶左右空白，看起來像「 - 」
            "{time_part}Part{}：{}{tag}{date}-{}{}",
            p.number, p.title, p.number, p.credits
        ));
    }

    let mut text = out.join("\n");
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(text: &str, time: &str) -> SegmentInput {
        SegmentInput {
            text: text.into(),
            time: time.into(),
            link: String::new(),
            producer: String::new(),
        }
    }

    #[test]
    fn producers_follow_host_in_title_and_full_lines() {
        let mut d = doc(vec![
            seg("甲標題甲標題甲", ""),
            seg("乙標題乙標題乙", "1:00"),
        ]);
        d.segments[1].producer = " 林廷輝，王小明、林廷輝,張炤和 ".into();
        let r = render(&d);
        assert!(r
            .text
            .contains("甲標題甲標題甲【關鍵時刻】20261016-1張炤和\n"));
        assert!(r
            .text
            .contains("乙標題乙標題乙【關鍵時刻】20261016-2張炤和 林廷輝 王小明\n"));
        assert!(r.text.contains(
            "(00:01:00)Part2：乙標題乙標題乙【關鍵時刻】20261016-2張炤和 林廷輝 王小明\n"
        ));
        assert_eq!(
            r.parts[1].title_line,
            "乙標題乙標題乙【關鍵時刻】20261016-2張炤和 林廷輝 王小明"
        );
    }

    fn doc(segments: Vec<SegmentInput>) -> DocumentInput {
        DocumentInput {
            date: "20261016".into(),
            segments,
            full_link: String::new(),
            settings: Settings {
                show_header: false,
                ..Settings::default()
            },
        }
    }

    #[test]
    fn empty_segments_are_skipped_silently() {
        let r = render(&doc(vec![
            seg("開場\n標題一!\n國禎\n標題一!\n標題二?", ""),
            seg("", ""),
            seg("政峰\n第三段的標題很長很長", "0:44:59"),
        ]));
        assert!(r.text.contains("標題一！【關鍵時刻】20261016-1張炤和"));
        assert!(r
            .text
            .contains("=======\n第三段\n\n第三段的標題很長很長【關鍵時刻】"));
        assert!(!r.text.contains("第二段"));
        assert!(r
            .text
            .contains("(00:00:00)Part1：標題一！【關鍵時刻】20261016-1張炤和"));
        assert!(r
            .text
            .contains("(00:44:59)Part3：第三段的標題很長很長【關鍵時刻】20261016-3張炤和"));
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    }

    #[test]
    fn parts_list_title_lines_for_file_names() {
        let r = render(&doc(vec![seg("", ""), seg("乙標題乙標題乙", "1:00")]));
        assert_eq!(r.parts.len(), 1);
        assert_eq!(r.parts[0].number, 2);
        assert_eq!(
            r.parts[0].title_line,
            "乙標題乙標題乙【關鍵時刻】20261016-2張炤和"
        );
    }

    #[test]
    fn missing_time_after_first_segment_warns_and_shows_placeholder() {
        let r = render(&doc(vec![
            seg("甲標題甲標題甲", ""),
            seg("乙標題乙標題乙", ""),
        ]));
        assert!(r.text.contains("(--:--:--)Part2："));
        assert_eq!(r.warnings.len(), 1);
        assert_eq!(r.warnings[0].segment, Some(2));
    }

    #[test]
    fn non_increasing_time_warns() {
        let r = render(&doc(vec![
            seg("甲標題甲標題甲", "0"),
            seg("乙標題乙標題乙", "30:00"),
            seg("丙標題丙標題丙", "20:00"),
        ]));
        assert_eq!(r.warnings.len(), 1);
        assert_eq!(r.warnings[0].segment, Some(3));
        assert_eq!(r.times[2].as_deref(), Some("00:20:00"));
    }

    #[test]
    fn bad_date_warns() {
        let mut d = doc(vec![]);
        d.date = "2026/10/16".into();
        assert_eq!(render(&d).warnings.len(), 1);
    }

    #[test]
    fn default_output_labels_each_segment_at_its_start() {
        let r = render(&doc(vec![
            seg("甲標題甲標題甲", ""),
            seg("乙標題乙標題乙", "1:00"),
        ]));
        assert!(r.text.starts_with(
            "第一段\n\n甲標題甲標題甲【關鍵時刻】20261016-1張炤和\n\n甲標題甲標題甲\n\n=======\n第二段\n\n乙標題"
        ));
        assert!(r
            .text
            .contains("張炤和\n\n乙標題乙標題乙\n\n=======\n全集\n"));
        assert!(!r.text.contains("1."));
        assert!(!r.text.contains("open"));
    }

    #[test]
    fn label_follows_segment_number_when_first_is_empty() {
        let r = render(&doc(vec![seg("", ""), seg("乙標題乙標題乙", "1:00")]));
        assert!(r.text.starts_with("第二段\n\n乙標題"));
    }

    #[test]
    fn settings_change_host_tag_and_layout() {
        let mut d = doc(vec![seg("甲標題甲標題甲", "")]);
        d.settings = Settings {
            host: "代班主持".into(),
            program_tag: "【別的節目】".into(),
            label_segments: false,
            number_line: true,
            show_header: true,
            ..Settings::default()
        };
        let r = render(&d);
        assert!(r.text.starts_with("20261016關鍵標題1-6\n"));
        assert!(r
            .text
            .contains("甲標題甲標題甲【別的節目】20261016-1代班主持"));
        assert!(r
            .text
            .contains("(00:00:00)Part1：甲標題甲標題甲【別的節目】20261016-1代班主持"));
        assert!(!r.text.contains("第一段"));
        assert!(r.text.contains("\nopen\n\n甲標題"));
        assert!(r.text.contains("代班主持\n\n\n1.\n甲標題"));
    }

    #[test]
    fn fullwidth_timestamps_when_setting_off() {
        let mut d = doc(vec![seg("甲標題甲標題甲", "1:02:03")]);
        d.settings.halfwidth_timestamps = false;
        assert!(render(&d).text.contains("（01：02：03）Part1："));
    }

    #[test]
    fn header_lists_youtube_links() {
        let mut d = doc(vec![
            seg("甲標題甲標題甲", ""),
            seg("乙標題乙標題乙", "1:00"),
        ]);
        d.settings.show_header = true;
        d.segments[0].link = " https://youtu.be/aaa ".into();
        d.full_link = "https://youtu.be/full".into();
        let r = render(&d);
        assert!(r.text.starts_with(
            "20261016關鍵標題1-6\n\n串一 https://youtu.be/aaa\n串二 \n串三 \n串四 \n串五 \n串六 \n\n全集 https://youtu.be/full\n=======\n\n第一段\n"
        ));
    }

    #[test]
    fn crlf_conversion_is_idempotent() {
        assert_eq!(to_crlf("a\nb\r\nc"), "a\r\nb\r\nc");
    }

    #[test]
    fn file_name_follows_template() {
        assert_eq!(file_name("20261014"), "20261014關鍵標題1-6.txt");
    }

    #[test]
    fn segment_names_and_numbers() {
        assert_eq!(segment_name(6), "六");
        assert_eq!(segment_name(7), "七");
        assert_eq!(segment_name(10), "十");
        assert_eq!(segment_name(12), "十二");
        assert_eq!(segment_name(23), "二十三");
        assert_eq!(
            parse_segment_number("七 https://x"),
            Some((7, " https://x"))
        );
        assert_eq!(parse_segment_number("７："), Some((7, "：")));
        assert_eq!(parse_segment_number("10張炤和"), Some((10, "張炤和")));
        assert_eq!(parse_segment_number("十"), Some((10, "")));
        assert_eq!(parse_segment_number("11"), None, "超過 MAX_SEGMENTS");
        assert_eq!(parse_segment_number("0"), None);
        assert_eq!(parse_segment_number("段"), None);
        assert_eq!(segment_label("第七段"), Some(7));
        assert_eq!(segment_label(" 第7段 "), Some(7));
        assert_eq!(segment_label("第段"), None);
        assert_eq!(segment_label("第七段落"), None);
    }

    /// 有些天有第七段：檔頭列到串七、段號標第七段、全集列 Part7；檔名和日期標題還是 1-6
    #[test]
    fn seventh_segment_follows_the_same_format() {
        let mut segs: Vec<SegmentInput> = (1..=6)
            .map(|n| seg(&format!("第{n}段的標題很長很長"), &format!("{n}0:00")))
            .collect();
        segs.push(seg("七段的標題很長很長", "1:10:00"));
        segs[6].link = "https://youtu.be/seven".into();
        let mut d = doc(segs);
        d.settings.show_header = true;
        let r = render(&d);
        assert!(r.text.starts_with(
            "20261016關鍵標題1-6
"
        ));
        assert!(r.text.contains(
            "串六 
串七 https://youtu.be/seven

全集 
"
        ));
        assert!(r.text.contains(
            "=======
第七段

七段的標題很長很長【關鍵時刻】20261016-7張炤和
"
        ));
        assert!(r.text.contains(
            "(01:10:00)Part7：七段的標題很長很長【關鍵時刻】20261016-7張炤和
"
        ));
        assert_eq!(r.parts.last().unwrap().number, 7);
        assert_eq!(r.times.len(), 7);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(file_name("20261016"), "20261016關鍵標題1-6.txt");
    }

    /// 多加的第七段還空著：檔頭照樣列串七（共用資料夾的別台電腦才知道有第七段），內文不出現
    #[test]
    fn empty_seventh_segment_only_in_header() {
        let mut segs: Vec<SegmentInput> = (0..7).map(|_| seg("", "")).collect();
        segs[0] = seg("甲標題甲標題甲", "");
        let mut d = doc(segs);
        d.settings.show_header = true;
        let r = render(&d);
        assert!(r.text.contains(
            "串六 
串七 

全集"
        ));
        assert!(!r.text.contains("第七段") && !r.text.contains("Part7"));
    }

    #[test]
    fn format_chapter_timecode_rounding() {
        assert_eq!(format_chapter_timecode(0.0), "00:00:00");
        assert_eq!(format_chapter_timecode(-1.0), "00:00:00");
        assert_eq!(format_chapter_timecode(10.0000001), "00:00:10");
        assert_eq!(format_chapter_timecode(10.01), "00:00:11");
        assert_eq!(format_chapter_timecode(3661.2), "01:01:02");
    }

    #[test]
    fn apply_chapters_to_script_preserves_document_and_updates_times() {
        let mut s1 = seg("一段標題測試內容\n這是一條內文\n#關鍵字", "00:00:00");
        s1.link = "https://youtu.be/seg1".into();
        s1.producer = "王小明".into();
        let mut s2 = seg("二段標題測試內容\n第二段內文", "");
        s2.link = "https://youtu.be/seg2".into();
        let mut d = doc(vec![
            s1,
            s2,
            seg("", ""),
            seg("", ""),
            seg("", ""),
            seg("", ""),
        ]);
        d.full_link = "https://youtu.be/full".into();
        d.settings.show_header = true;
        let original = render(&d).text;

        let applied = apply_chapters_to_script(
            &format!("\u{feff}{original}"),
            &[(1, 0.0), (2, 745.05)],
            &d.settings,
            "20261228",
        )
        .unwrap();
        assert!(applied.changed);
        assert_eq!(
            applied.entries,
            vec![(1, "00:00:00".to_string()), (2, "00:12:26".to_string())]
        );
        assert!(applied.rendered_text.contains("串一 https://youtu.be/seg1"));
        assert!(applied.rendered_text.contains("串二 https://youtu.be/seg2"));
        assert!(applied.rendered_text.contains("全集 https://youtu.be/full"));
        assert!(applied.rendered_text.contains("張炤和 王小明"));
        assert!(applied.rendered_text.contains(",關鍵字"));
        assert!(applied
            .rendered_text
            .contains("(00:00:00)Part1：一段標題測試內容【關鍵時刻】20261016-1張炤和 王小明"));
        assert!(applied
            .rendered_text
            .contains("(00:12:26)Part2：二段標題測試內容【關鍵時刻】20261016-2張炤和"));

        let second = apply_chapters_to_script(
            &applied.rendered_text,
            &[(1, 0.0), (2, 745.05)],
            &d.settings,
            "20261228",
        )
        .unwrap();
        assert!(!second.changed);
    }
}

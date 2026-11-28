//! 把匯出的 txt（`render` 的成品）拆回文稿頁的輸入：日期、各段內容、時間、YT 連結。
//!
//! 匯出時講者名字行已經刪掉，匯入後也不會回來；但它們本來就不進成品，所以
//! 匯入 → 再匯出的結果和原檔一字不差（見測試）。每段還原成「開場＋段標題＋標題列表」，
//! 開場那行就是段標題，解析時不會被當成列表的一條。

use crate::render::{parse_segment_number, segment_label, SEGMENT_COUNT};
use crate::settings::Settings;
use serde::Serialize;

const DIVIDER: &str = "=======";

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ImportedSegment {
    pub text: String,
    /// `00:27:08`；匯出檔裡是 `--:--:--` 或沒有就空白
    pub time: String,
    pub link: String,
    /// 標題行主持人後面的製作人（`張炤和 林廷輝` → `林廷輝`）
    pub producer: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ImportedDocument {
    /// 找不到就空白（畫面上保留原本的日期）
    pub date: String,
    pub full_link: String,
    /// 至少六段；檔案裡有第七段（檔頭「串七」、標題行「-7」、全集「Part7」）就到第七段。沒有內容的段落 text 為空
    pub segments: Vec<ImportedSegment>,
}

fn fold_digits(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
            '：' => ':',
            '－' => '-',
            _ => c,
        })
        .collect()
}

/// 第 n 段（1 起算）要有位置放：不夠就補空段
fn segment_mut(doc: &mut ImportedDocument, n: usize) -> &mut ImportedSegment {
    if doc.segments.len() < n {
        doc.segments.resize(n, ImportedSegment::default());
    }
    &mut doc.segments[n - 1]
}

/// 開頭是阿拉伯數字（含全形）的段號 →（段號, 後面的字）。標題行、全集行的段號只會是數字。
fn digit_segment(s: &str) -> Option<(usize, &str)> {
    s.starts_with(|c: char| c.is_ascii_digit() || ('０'..='９').contains(&c))
        .then(|| parse_segment_number(s))
        .flatten()
}

fn strip_separator(s: &str) -> &str {
    s.trim().trim_start_matches([':', '：']).trim()
}

fn looks_like_url(s: &str) -> bool {
    s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with("youtu")
        || s.starts_with("www.")
}

/// 檔頭的 `串一 https://…` → (段號, 連結)。同事手寫時會打成「拆一」、「串1」、「串一：」，都認。
fn header_link(line: &str) -> Option<(usize, &str)> {
    let rest = line
        .strip_prefix('串')
        .or_else(|| line.strip_prefix('拆'))?;
    let (n, rest) = parse_segment_number(rest)?;
    Some((n, strip_separator(rest)))
}

/// `段標題【關鍵時刻】20261014-1張炤和 林廷輝` → (段標題, 日期, 段號, 製作人)。全集行（`(…)Part1：`）不算。
fn split_title_line<'a>(
    line: &'a str,
    settings: &Settings,
) -> Option<(&'a str, String, usize, String)> {
    let tag = settings.program_tag.trim();
    let at = if tag.is_empty() {
        None
    } else {
        line.rfind(tag)
    }?;
    let title = &line[..at];
    let rest = fold_digits(&line[at + tag.len()..]);
    let (date, rest) = rest.split_once('-')?;
    if date.len() != 8 || !date.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (number, credits) = digit_segment(rest)?;
    if title.trim().is_empty() {
        return None;
    }
    // 段號後面是主持人，再後面（空格隔開）是製作人
    let credits = credits.trim();
    let host = settings.host.trim();
    let producer = match credits.strip_prefix(host).filter(|_| !host.is_empty()) {
        Some(p) => p.trim(),
        None => credits
            .split_once(char::is_whitespace)
            .map_or("", |(_, p)| p.trim()),
    };
    Some((title, date.to_string(), number, producer.to_string()))
}

/// 全集段的 `(00:27:08)Part3：…` 或 `（００：２７：０８）Part3：…` → (段號, 時間)
fn full_line_time(line: &str) -> Option<(usize, String)> {
    let line = fold_digits(line);
    let rest = line.strip_prefix('(').or_else(|| line.strip_prefix('（'))?;
    let close = rest.find([')', '）'])?;
    let time = rest[..close].trim().to_string();
    let after = rest[close..].trim_start_matches([')', '）']);
    let (number, _) = digit_segment(after.strip_prefix("Part")?)?;
    let valid =
        time.split(':').count() == 3 && time.chars().all(|c| c.is_ascii_digit() || c == ':');
    Some((number, if valid { time } else { String::new() }))
}

pub fn import(text: &str, settings: &Settings) -> ImportedDocument {
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let mut doc = ImportedDocument {
        segments: vec![ImportedSegment::default(); SEGMENT_COUNT],
        ..Default::default()
    };

    // 檔頭：日期標題、串一～串六、全集（連結空白就留空）
    // 檔頭（第一個 ======= 之前）：日期標題、串一～串六、全集。同事手改時常把日期標題刪掉，
    // 所以只要這塊裡有日期標題或串N／拆N 連結行，就當成檔頭；不然（沒開檔頭）就是第一段的內容。
    let mut body_start = 0;
    if let Some(first) = lines.iter().position(|l| !l.trim().is_empty()) {
        let end = lines[first..]
            .iter()
            .position(|l| l.trim() == DIVIDER)
            .map_or(lines.len(), |p| first + p + 1);
        let header: Vec<&str> = lines[first..end].iter().map(|l| l.trim()).collect();
        let head = header[0];
        let date = head
            .split("關鍵標題")
            .next()
            .filter(|d| head.contains("關鍵標題") && d.len() == 8);
        if date.is_some() || header.iter().any(|l| header_link(l).is_some()) {
            doc.date = date.unwrap_or_default().to_string();
            for (k, line) in header.iter().enumerate() {
                // 連結換到下一行貼的也算：下一行是網址、不是另一個串N／全集
                let next_url = header.get(k + 1).filter(|l| looks_like_url(l)).copied();
                if let Some((n, link)) = header_link(line) {
                    segment_mut(&mut doc, n).link = if link.is_empty() {
                        next_url.unwrap_or("")
                    } else {
                        link
                    }
                    .to_string();
                } else if let Some(rest) = line.strip_prefix("全集") {
                    let link = strip_separator(rest);
                    doc.full_link = if link.is_empty() {
                        next_url.unwrap_or("")
                    } else {
                        link
                    }
                    .to_string();
                }
            }
            body_start = end;
        }
    }

    // 內文：用 ======= 分成一塊一塊；最後一塊是「全集」時間表
    let mut blocks: Vec<Vec<&str>> = vec![Vec::new()];
    for line in &lines[body_start..] {
        if line.trim() == DIVIDER {
            blocks.push(Vec::new());
        } else {
            blocks.last_mut().unwrap().push(line.trim());
        }
    }

    let mut next_free = 0;
    for block in blocks {
        let content: Vec<&str> = block.into_iter().filter(|l| !l.is_empty()).collect();
        if content.first() == Some(&"全集") {
            for line in &content[1..] {
                if let Some((n, time)) = full_line_time(line) {
                    segment_mut(&mut doc, n).time = time;
                }
            }
            continue;
        }
        // 段號標註（open／第N段）和「1.」編號行不是內容
        let content: Vec<&str> = content
            .into_iter()
            .filter(|l| {
                *l != "open"
                    && segment_label(l).is_none()
                    && !(l.ends_with('.')
                        && l[..l.len() - 1].chars().all(|c| c.is_ascii_digit())
                        && l.len() > 1)
            })
            .collect();
        let Some(pos) = content
            .iter()
            .position(|l| split_title_line(l, settings).is_some())
        else {
            continue;
        };
        let (title, date, number, producer) = split_title_line(content[pos], settings).unwrap();
        if doc.date.is_empty() {
            doc.date = date;
        }
        // 段號在標題行裡；已經被佔用（不該發生）就依序放到下一個空的段
        segment_mut(&mut doc, number);
        let mut index = number - 1;
        if !doc.segments[index].text.is_empty() {
            while next_free < doc.segments.len() && !doc.segments[next_free].text.is_empty() {
                next_free += 1;
            }
            if next_free >= doc.segments.len() {
                continue;
            }
            index = next_free;
        }
        let list = content[pos + 1..].join("\n");
        doc.segments[index].text = format!("開場\n{title}\n{list}").trim_end().to_string();
        doc.segments[index].producer = producer;
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::{render, DocumentInput, SegmentInput};

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/20261014/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn original() -> DocumentInput {
        let times: Vec<String> = fixture("times.txt").lines().map(str::to_string).collect();
        DocumentInput {
            date: "20261014".into(),
            segments: (1..=6)
                .map(|n| SegmentInput {
                    text: fixture(&format!("seg{n}.txt")),
                    time: times[n - 1].clone(),
                    link: if n == 2 {
                        "https://youtu.be/abc".into()
                    } else {
                        String::new()
                    },
                    producer: if n == 6 {
                        "林廷輝, 王小明".into()
                    } else {
                        String::new()
                    },
                })
                .collect(),
            full_link: "https://youtu.be/full".into(),
            settings: Settings::default(),
        }
    }

    fn back_to_input(doc: &ImportedDocument, settings: &Settings) -> DocumentInput {
        DocumentInput {
            date: doc.date.clone(),
            segments: doc
                .segments
                .iter()
                .map(|s| SegmentInput {
                    text: s.text.clone(),
                    time: s.time.clone(),
                    link: s.link.clone(),
                    producer: s.producer.clone(),
                })
                .collect(),
            full_link: doc.full_link.clone(),
            settings: settings.clone(),
        }
    }

    #[test]
    fn export_then_import_then_export_is_identical() {
        let input = original();
        let exported = render(&input).text;
        let imported = import(&exported, &input.settings);
        assert_eq!(imported.date, "20261014");
        assert_eq!(imported.full_link, "https://youtu.be/full");
        assert_eq!(imported.segments[1].link, "https://youtu.be/abc");
        assert_eq!(imported.segments[0].link, "", "empty links stay empty");
        assert_eq!(imported.segments[1].time, "00:27:08");
        assert_eq!(imported.segments[5].producer, "林廷輝 王小明");
        assert_eq!(imported.segments[0].producer, "");
        let again = render(&back_to_input(&imported, &input.settings)).text;
        assert_eq!(again, exported);
    }

    #[test]
    fn backend_keywords_block_round_trips() {
        let mut input = original();
        input.segments[0].text.push_str("\n#川普 #馬斯克#普丁\n");
        let exported = render(&input).text;
        assert!(
            exported.contains("#川普 #馬斯克#普丁\n\n後臺關鍵字\n,川普 ,馬斯克 ,普丁\n\n=======\n"),
            "{exported}"
        );
        let imported = import(&exported, &input.settings);
        let again = render(&back_to_input(&imported, &input.settings)).text;
        assert_eq!(again, exported, "匯入再匯出不會多一份後臺關鍵字");
        assert_eq!(again.matches("後臺關鍵字").count(), 1);
    }

    #[test]
    fn hand_written_header_links_are_recognised() {
        let input = original();
        let body = render(&input).text;
        let body = &body[body.find("=======").unwrap()..];
        let header = "20261014關鍵標題1-6\n\n拆一 https://youtu.be/a\n串2：https://youtu.be/b\n串三\nhttps://youtu.be/c\n串四 \n串五\n串六\n\n全集：https://youtu.be/full\n";
        let doc = import(&format!("{header}{body}"), &input.settings);
        let links: Vec<&str> = doc.segments.iter().map(|s| s.link.as_str()).collect();
        assert_eq!(
            links,
            [
                "https://youtu.be/a",
                "https://youtu.be/b",
                "https://youtu.be/c",
                "",
                "",
                ""
            ]
        );
        assert_eq!(doc.full_link, "https://youtu.be/full");
    }

    #[test]
    fn header_without_date_title_still_gives_links() {
        // 實際檔案：同事把「20261016關鍵標題1-6」那行刪了，檔頭直接從「拆1」開始
        let input = original();
        let exported = render(&input).text;
        let body = &exported[exported.find("=======").unwrap()..];
        let header = "拆1 https://youtu.be/a\n拆2 https://youtu.be/b\n拆3\n拆4\n拆5\n拆6\n\n全集 https://youtu.be/full\n\n";
        let doc = import(&format!("{header}{body}"), &input.settings);
        assert_eq!(doc.segments[0].link, "https://youtu.be/a");
        assert_eq!(doc.segments[1].link, "https://youtu.be/b");
        assert_eq!(doc.full_link, "https://youtu.be/full");
        assert_eq!(doc.date, "20261014", "date comes from the title lines");
        assert!(doc.segments.iter().all(|s| !s.text.is_empty()));
    }

    #[test]
    fn crlf_file_with_bom_imports_the_same() {
        let input = original();
        let exported = render(&input).text;
        let file = format!("\u{feff}{}", crate::render::to_crlf(&exported));
        assert_eq!(
            import(&file, &input.settings),
            import(&exported, &input.settings)
        );
    }

    #[test]
    fn missing_segments_stay_empty_and_others_keep_their_numbers() {
        let mut input = original();
        input.segments[1].text.clear();
        input.segments[4].text.clear();
        let exported = render(&input).text;
        let imported = import(&exported, &input.settings);
        assert!(imported.segments[1].text.is_empty());
        assert!(imported.segments[4].text.is_empty());
        assert!(!imported.segments[2].text.is_empty());
        assert_eq!(
            render(&back_to_input(&imported, &input.settings)).text,
            exported
        );
    }

    #[test]
    fn other_layout_settings_round_trip_too() {
        // 範本原樣：open、1. 編號行、全形時間、沒有檔頭
        let mut input = original();
        input.settings.label_segments = false;
        input.settings.number_line = true;
        input.settings.halfwidth_timestamps = false;
        input.settings.show_header = false;
        let exported = render(&input).text;
        let imported = import(&exported, &input.settings);
        assert_eq!(
            imported.date, "20261014",
            "date comes from the title lines without a header"
        );
        assert_eq!(imported.segments[2].time, "00:44:59");
        assert_eq!(
            render(&back_to_input(&imported, &input.settings)).text,
            exported
        );
    }

    /// 有第七段的那天：匯出 → 匯入 → 再匯出一字不差，第七段的內容、時間、連結、製作人都回來
    #[test]
    fn seventh_segment_round_trips() {
        let mut input = original();
        input.segments.push(SegmentInput {
            text: "七段
政峰
第七段的標題很長很長
第七段的第二條標題"
                .into(),
            time: "1:40:00".into(),
            link: "https://youtu.be/seven".into(),
            producer: "陳大文".into(),
        });
        let exported = render(&input).text;
        let imported = import(&exported, &input.settings);
        assert_eq!(imported.segments.len(), 7);
        assert_eq!(imported.segments[6].time, "01:40:00");
        assert_eq!(imported.segments[6].link, "https://youtu.be/seven");
        assert_eq!(imported.segments[6].producer, "陳大文");
        assert!(imported.segments[6].text.starts_with(
            "開場
第七段的標題很長很長
"
        ));
        assert_eq!(
            render(&back_to_input(&imported, &input.settings)).text,
            exported
        );
    }

    /// 第七段還空著、只有檔頭的「串七」：匯入後還是七段（別台電腦按了新增段落）
    #[test]
    fn empty_seventh_from_header() {
        let doc = import(
            "20261016關鍵標題1-6

串一 
串六 
串七 

全集 
=======

全集
",
            &Settings::default(),
        );
        assert_eq!(doc.segments.len(), 7);
        assert!(doc.segments.iter().all(|s| s.text.is_empty()));
    }

    /// 沒有第七段的舊檔照常是六段
    #[test]
    fn old_files_stay_six_segments() {
        let input = original();
        let imported = import(&render(&input).text, &input.settings);
        assert_eq!(imported.segments.len(), SEGMENT_COUNT);
        assert_eq!(
            import("", &Settings::default()).segments.len(),
            SEGMENT_COUNT
        );
    }
}

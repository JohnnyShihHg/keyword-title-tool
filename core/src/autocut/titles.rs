//! 文稿解析＋OCR 文字對段落。

use std::collections::BTreeMap;

/// 每段的標題清單，每行標題存成「兩字一組」
pub type Titles = BTreeMap<usize, Vec<Vec<(char, char)>>>;

/// OCR 文字與標題的最低字組（bigram）命中率（與 bars.rs 共用）
pub(crate) const BIGRAM_MATCH: f32 = 0.6;
/// 字組命中率因短字串／錯字跌破 BIGRAM_MATCH 時，改用 rapidfuzz 字元相似度比對的門檻
const FUZZ_MATCH: f32 = 0.70;
/// 滑動視窗容許的字數差（OCR 漏字或多讀最多 2 字）與 OCR 超出標題長度的容許上限
const FUZZ_WINDOW_SLACK: usize = 2;
/// 剪枝上界與 score_cutoff 的浮點安全餘裕，確保下界剪枝絕不產生假陰性
const BOUND_EPS: f64 = 1e-6;

/// 異體字與明確一對一簡轉繁正規化表（嚴格依鍵遞增排序供二分搜尋）
const CHAR_MAP: &[(char, char)] = &[
    ('万', '萬'),
    ('与', '與'),
    ('专', '專'),
    ('业', '業'),
    ('东', '東'),
    ('严', '嚴'),
    ('丧', '喪'),
    ('个', '個'),
    ('丰', '豐'),
    ('临', '臨'),
    ('为', '為'),
    ('丽', '麗'),
    ('举', '舉'),
    ('义', '義'),
    ('乌', '烏'),
    ('乐', '樂'),
    ('习', '習'),
    ('书', '書'),
    ('买', '買'),
    ('乱', '亂'),
    ('争', '爭'),
    ('于', '於'),
    ('亚', '亞'),
    ('产', '產'),
    ('亲', '親'),
    ('亿', '億'),
    ('仅', '僅'),
    ('从', '從'),
    ('仓', '倉'),
    ('仪', '儀'),
    ('们', '們'),
    ('价', '價'),
    ('众', '眾'),
    ('优', '優'),
    ('会', '會'),
    ('伟', '偉'),
    ('传', '傳'),
    ('伤', '傷'),
    ('伦', '倫'),
    ('伪', '偽'),
    ('体', '體'),
    ('侦', '偵'),
    ('侧', '側'),
    ('侨', '僑'),
    ('储', '儲'),
    ('儿', '兒'),
    ('党', '黨'),
    ('兰', '蘭'),
    ('关', '關'),
    ('兴', '興'),
    ('养', '養'),
    ('内', '內'),
    ('军', '軍'),
    ('农', '農'),
    ('冲', '衝'),
    ('决', '決'),
    ('况', '況'),
    ('冻', '凍'),
    ('净', '淨'),
    ('凉', '涼'),
    ('减', '減'),
    ('凤', '鳳'),
    ('凭', '憑'),
    ('击', '擊'),
    ('刘', '劉'),
    ('则', '則'),
    ('刚', '剛'),
    ('创', '創'),
    ('删', '刪'),
    ('别', '別'),
    ('剑', '劍'),
    ('剧', '劇'),
    ('劝', '勸'),
    ('办', '辦'),
    ('务', '務'),
    ('动', '動'),
    ('劳', '勞'),
    ('势', '勢'),
    ('勋', '勳'),
    ('区', '區'),
    ('医', '醫'),
    ('华', '華'),
    ('协', '協'),
    ('单', '單'),
    ('卖', '賣'),
    ('卢', '盧'),
    ('卫', '衛'),
    ('却', '卻'),
    ('卽', '即'),
    ('厂', '廠'),
    ('厅', '廳'),
    ('历', '歷'),
    ('压', '壓'),
    ('厌', '厭'),
    ('厕', '廁'),
    ('县', '縣'),
    ('参', '參'),
    ('双', '雙'),
    ('发', '發'),
    ('变', '變'),
    ('叙', '敘'),
    ('叠', '疊'),
    ('号', '號'),
    ('叹', '嘆'),
    ('吓', '嚇'),
    ('吗', '嗎'),
    ('吴', '吳'),
    ('吿', '告'),
    ('员', '員'),
    ('响', '響'),
    ('哑', '啞'),
    ('啓', '啟'),
    ('团', '團'),
    ('园', '園'),
    ('围', '圍'),
    ('国', '國'),
    ('图', '圖'),
    ('圆', '圓'),
    ('圣', '聖'),
    ('场', '場'),
    ('坏', '壞'),
    ('块', '塊'),
    ('坚', '堅'),
    ('坛', '壇'),
    ('坝', '壩'),
    ('坠', '墜'),
    ('垒', '壘'),
    ('垦', '墾'),
    ('垫', '墊'),
    ('声', '聲'),
    ('处', '處'),
    ('备', '備'),
    ('头', '頭'),
    ('夸', '誇'),
    ('夺', '奪'),
    ('奋', '奮'),
    ('奖', '獎'),
    ('奥', '奧'),
    ('妈', '媽'),
    ('孙', '孫'),
    ('学', '學'),
    ('宁', '寧'),
    ('宝', '寶'),
    ('实', '實'),
    ('审', '審'),
    ('宪', '憲'),
    ('宫', '宮'),
    ('宽', '寬'),
    ('宾', '賓'),
    ('对', '對'),
    ('寻', '尋'),
    ('导', '導'),
    ('将', '將'),
    ('尔', '爾'),
    ('尘', '塵'),
    ('尝', '嘗'),
    ('尸', '屍'),
    ('尽', '盡'),
    ('层', '層'),
    ('属', '屬'),
    ('岁', '歲'),
    ('岛', '島'),
    ('峡', '峽'),
    ('峯', '峰'),
    ('币', '幣'),
    ('师', '師'),
    ('带', '帶'),
    ('帮', '幫'),
    ('广', '廣'),
    ('庆', '慶'),
    ('库', '庫'),
    ('应', '應'),
    ('庙', '廟'),
    ('庞', '龐'),
    ('废', '廢'),
    ('开', '開'),
    ('异', '異'),
    ('张', '張'),
    ('弹', '彈'),
    ('强', '強'),
    ('归', '歸'),
    ('当', '當'),
    ('录', '錄'),
    ('彻', '徹'),
    ('怀', '懷'),
    ('态', '態'),
    ('怜', '憐'),
    ('总', '總'),
    ('恶', '惡'),
    ('恼', '惱'),
    ('惊', '驚'),
    ('惨', '慘'),
    ('惯', '慣'),
    ('愿', '願'),
    ('战', '戰'),
    ('户', '戶'),
    ('戸', '戶'),
    ('执', '執'),
    ('扩', '擴'),
    ('扫', '掃'),
    ('扬', '揚'),
    ('扰', '擾'),
    ('护', '護'),
    ('报', '報'),
    ('担', '擔'),
    ('拟', '擬'),
    ('拥', '擁'),
    ('拨', '撥'),
    ('择', '擇'),
    ('挂', '掛'),
    ('损', '損'),
    ('换', '換'),
    ('据', '據'),
    ('摆', '擺'),
    ('摇', '搖'),
    ('摊', '攤'),
    ('敌', '敵'),
    ('敍', '敘'),
    ('敎', '教'),
    ('数', '數'),
    ('断', '斷'),
    ('无', '無'),
    ('旣', '既'),
    ('时', '時'),
    ('显', '顯'),
    ('晋', '晉'),
    ('暂', '暫'),
    ('术', '術'),
    ('机', '機'),
    ('杀', '殺'),
    ('杂', '雜'),
    ('权', '權'),
    ('条', '條'),
    ('来', '來'),
    ('杨', '楊'),
    ('极', '極'),
    ('构', '構'),
    ('枪', '槍'),
    ('标', '標'),
    ('栋', '棟'),
    ('栏', '欄'),
    ('树', '樹'),
    ('样', '樣'),
    ('档', '檔'),
    ('桥', '橋'),
    ('检', '檢'),
    ('楼', '樓'),
    ('欢', '歡'),
    ('欧', '歐'),
    ('歼', '殲'),
    ('残', '殘'),
    ('毁', '毀'),
    ('毕', '畢'),
    ('气', '氣'),
    ('氢', '氫'),
    ('汇', '匯'),
    ('汉', '漢'),
    ('沟', '溝'),
    ('没', '沒'),
    ('沪', '滬'),
    ('泽', '澤'),
    ('洁', '潔'),
    ('测', '測'),
    ('济', '濟'),
    ('涛', '濤'),
    ('涨', '漲'),
    ('渐', '漸'),
    ('湾', '灣'),
    ('灭', '滅'),
    ('灵', '靈'),
    ('灾', '災'),
    ('点', '點'),
    ('炼', '煉'),
    ('热', '熱'),
    ('爱', '愛'),
    ('爲', '為'),
    ('爷', '爺'),
    ('牵', '牽'),
    ('犹', '猶'),
    ('独', '獨'),
    ('猎', '獵'),
    ('献', '獻'),
    ('环', '環'),
    ('现', '現'),
    ('电', '電'),
    ('画', '畫'),
    ('畅', '暢'),
    ('疗', '療'),
    ('疯', '瘋'),
    ('瘫', '癱'),
    ('监', '監'),
    ('盖', '蓋'),
    ('盘', '盤'),
    ('眞', '真'),
    ('着', '著'),
    ('睁', '睜'),
    ('码', '碼'),
    ('砖', '磚'),
    ('硏', '研'),
    ('确', '確'),
    ('离', '離'),
    ('种', '種'),
    ('积', '積'),
    ('称', '稱'),
    ('税', '稅'),
    ('稳', '穩'),
    ('穷', '窮'),
    ('竞', '競'),
    ('笔', '筆'),
    ('签', '簽'),
    ('简', '簡'),
    ('类', '類'),
    ('粮', '糧'),
    ('綫', '線'),
    ('纠', '糾'),
    ('红', '紅'),
    ('约', '約'),
    ('级', '級'),
    ('纪', '紀'),
    ('纯', '純'),
    ('纲', '綱'),
    ('纳', '納'),
    ('纵', '縱'),
    ('纷', '紛'),
    ('纸', '紙'),
    ('纽', '紐'),
    ('线', '線'),
    ('练', '練'),
    ('组', '組'),
    ('细', '細'),
    ('终', '終'),
    ('经', '經'),
    ('结', '結'),
    ('给', '給'),
    ('统', '統'),
    ('继', '繼'),
    ('绩', '績'),
    ('续', '續'),
    ('维', '維'),
    ('绵', '綿'),
    ('综', '綜'),
    ('绿', '綠'),
    ('缓', '緩'),
    ('编', '編'),
    ('缘', '緣'),
    ('缩', '縮'),
    ('网', '網'),
    ('罗', '羅'),
    ('罚', '罰'),
    ('罢', '罷'),
    ('羣', '群'),
    ('职', '職'),
    ('联', '聯'),
    ('胜', '勝'),
    ('脉', '脈'),
    ('脑', '腦'),
    ('脱', '脫'),
    ('脸', '臉'),
    ('臺', '台'),
    ('舰', '艦'),
    ('节', '節'),
    ('苏', '蘇'),
    ('苹', '蘋'),
    ('范', '範'),
    ('荣', '榮'),
    ('药', '藥'),
    ('获', '獲'),
    ('营', '營'),
    ('萨', '薩'),
    ('蓝', '藍'),
    ('虚', '虛'),
    ('衆', '眾'),
    ('衞', '衛'),
    ('补', '補'),
    ('装', '裝'),
    ('裏', '裡'),
    ('见', '見'),
    ('观', '觀'),
    ('规', '規'),
    ('视', '視'),
    ('览', '覽'),
    ('觉', '覺'),
    ('触', '觸'),
    ('説', '說'),
    ('认', '認'),
    ('讨', '討'),
    ('让', '讓'),
    ('议', '議'),
    ('讯', '訊'),
    ('记', '記'),
    ('讲', '講'),
    ('许', '許'),
    ('论', '論'),
    ('设', '設'),
    ('访', '訪'),
    ('证', '證'),
    ('评', '評'),
    ('识', '識'),
    ('诉', '訴'),
    ('词', '詞'),
    ('译', '譯'),
    ('试', '試'),
    ('诗', '詩'),
    ('话', '話'),
    ('该', '該'),
    ('详', '詳'),
    ('语', '語'),
    ('误', '誤'),
    ('说', '說'),
    ('请', '請'),
    ('诸', '諸'),
    ('诺', '諾'),
    ('读', '讀'),
    ('课', '課'),
    ('谁', '誰'),
    ('调', '調'),
    ('谈', '談'),
    ('谋', '謀'),
    ('谎', '謊'),
    ('谜', '謎'),
    ('谢', '謝'),
    ('谨', '謹'),
    ('负', '負'),
    ('财', '財'),
    ('责', '責'),
    ('败', '敗'),
    ('货', '貨'),
    ('质', '質'),
    ('贪', '貪'),
    ('贫', '貧'),
    ('购', '購'),
    ('贯', '貫'),
    ('贴', '貼'),
    ('贵', '貴'),
    ('贷', '貸'),
    ('贸', '貿'),
    ('费', '費'),
    ('贺', '賀'),
    ('资', '資'),
    ('赔', '賠'),
    ('赖', '賴'),
    ('赚', '賺'),
    ('赛', '賽'),
    ('赞', '讚'),
    ('赢', '贏'),
    ('趋', '趨'),
    ('车', '車'),
    ('轨', '軌'),
    ('转', '轉'),
    ('轮', '輪'),
    ('软', '軟'),
    ('轻', '輕'),
    ('载', '載'),
    ('较', '較'),
    ('辅', '輔'),
    ('辆', '輛'),
    ('辈', '輩'),
    ('辉', '輝'),
    ('输', '輸'),
    ('辞', '辭'),
    ('辩', '辯'),
    ('边', '邊'),
    ('达', '達'),
    ('迁', '遷'),
    ('过', '過'),
    ('迈', '邁'),
    ('运', '運'),
    ('还', '還'),
    ('这', '這'),
    ('进', '進'),
    ('远', '遠'),
    ('违', '違'),
    ('连', '連'),
    ('迟', '遲'),
    ('适', '適'),
    ('选', '選'),
    ('逊', '遜'),
    ('递', '遞'),
    ('遗', '遺'),
    ('邮', '郵'),
    ('邻', '鄰'),
    ('郞', '郎'),
    ('鄕', '鄉'),
    ('释', '釋'),
    ('针', '針'),
    ('钉', '釘'),
    ('钓', '釣'),
    ('钟', '鐘'),
    ('钢', '鋼'),
    ('钱', '錢'),
    ('钻', '鑽'),
    ('铁', '鐵'),
    ('银', '銀'),
    ('销', '銷'),
    ('锁', '鎖'),
    ('锐', '銳'),
    ('错', '錯'),
    ('锡', '錫'),
    ('锦', '錦'),
    ('键', '鍵'),
    ('镇', '鎮'),
    ('镜', '鏡'),
    ('长', '長'),
    ('门', '門'),
    ('闭', '閉'),
    ('问', '問'),
    ('间', '間'),
    ('闷', '悶'),
    ('闹', '鬧'),
    ('闻', '聞'),
    ('阁', '閣'),
    ('阅', '閱'),
    ('阳', '陽'),
    ('阴', '陰'),
    ('阵', '陣'),
    ('阶', '階'),
    ('际', '際'),
    ('险', '險'),
    ('随', '隨'),
    ('隐', '隱'),
    ('难', '難'),
    ('雾', '霧'),
    ('静', '靜'),
    ('韩', '韓'),
    ('页', '頁'),
    ('顶', '頂'),
    ('项', '項'),
    ('顺', '順'),
    ('须', '須'),
    ('顾', '顧'),
    ('顿', '頓'),
    ('预', '預'),
    ('领', '領'),
    ('颇', '頗'),
    ('频', '頻'),
    ('颗', '顆'),
    ('题', '題'),
    ('颜', '顏'),
    ('额', '額'),
    ('风', '風'),
    ('飘', '飄'),
    ('飞', '飛'),
    ('饭', '飯'),
    ('饮', '飲'),
    ('饰', '飾'),
    ('饱', '飽'),
    ('馆', '館'),
    ('马', '馬'),
    ('驱', '驅'),
    ('驳', '駁'),
    ('驶', '駛'),
    ('驻', '駐'),
    ('驾', '駕'),
    ('骂', '罵'),
    ('验', '驗'),
    ('骑', '騎'),
    ('骗', '騙'),
    ('骚', '騷'),
    ('鱼', '魚'),
    ('鲁', '魯'),
    ('鲜', '鮮'),
    ('鸟', '鳥'),
    ('鸡', '雞'),
    ('鸣', '鳴'),
    ('鸭', '鴨'),
    ('鸿', '鴻'),
    ('鹤', '鶴'),
    ('鹰', '鷹'),
    ('麦', '麥'),
    ('黄', '黃'),
    ('黒', '黑'),
    ('齐', '齊'),
    ('齿', '齒'),
    ('龄', '齡'),
    ('龙', '龍'),
];

fn norm_char(c: char) -> char {
    let c = if ('！'..='～').contains(&c) {
        char::from_u32(c as u32 - 0xFEE0).unwrap_or(c)
    } else {
        c
    };
    CHAR_MAP
        .binary_search_by_key(&c, |&(k, _)| k)
        .map_or(c, |i| CHAR_MAP[i].1)
}

/// 只留中英數字，全形轉半形，並統一常見異體字與明確簡繁字
pub fn norm(s: &str) -> Vec<char> {
    s.chars()
        .map(norm_char)
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub fn bigrams(v: &[char]) -> Vec<(char, char)> {
    v.windows(2).map(|w| (w[0], w[1])).collect()
}

/// 文稿 → 每段的標題清單（第一段、第二段…；遇到「全集」就停）
///
/// 段落標記支援「第一段」「第1段」與單獨一行的「1.」；遇到「=======」分隔線該段結束
/// （下一段的 YT 標題常寫在分隔線和段落標記之間）。全集章節時間是全集做完才有的，不讀。
pub fn parse_titles(text: &str) -> Titles {
    let num = |s: &str| -> Option<usize> {
        let s = s.trim();
        if let Some(n) = crate::render::segment_label(s) {
            return Some(n);
        }
        s.strip_suffix('.')
            .or_else(|| s.strip_suffix('．'))
            .and_then(|t| t.parse().ok())
            .filter(|n| (1..=9).contains(n))
    };
    let mut out: Titles = BTreeMap::new();
    let mut cur: Option<usize> = None;
    // 檔頭也有一行「全集」（YT 連結還沒填時只剩「全集 」），讀過段落後的「全集」才是結尾
    let mut seen_segment = false;
    for line in text.lines() {
        let l = line.trim().trim_start_matches('\u{feff}');
        if l == "全集" && seen_segment {
            break;
        }
        if let Some(n) = num(l) {
            cur = Some(n);
            seen_segment = true;
            continue;
        }
        if l.starts_with('=') {
            cur = None;
            continue;
        }
        if l.is_empty()
            || l.starts_with('#')
            || l.contains("http")
            || crate::parse::is_keywords_heading(l)
            || crate::parse::is_keywords_line(l)
        {
            continue;
        }
        if let Some(n) = cur {
            let main = l.split('【').next().unwrap_or(l);
            let b = bigrams(&norm(main));
            if b.len() >= 6 {
                out.entry(n).or_default().push(b);
            }
        }
    }
    out
}

#[inline]
fn char_bit(c: char) -> u64 {
    1u64 << (((c as u32).wrapping_mul(0x9E37_79B9)) >> 26)
}

fn common_chars_count(
    ocr_chars: &[char],
    title_iter: impl Iterator<Item = char> + Clone,
    n: usize,
) -> usize {
    let mut common = 0usize;
    if n <= 64 {
        let mut used = 0u64;
        for &c in ocr_chars {
            for (j, t) in title_iter.clone().enumerate() {
                let bit = 1u64 << j;
                if (used & bit) == 0 && t == c {
                    used |= bit;
                    common += 1;
                    break;
                }
            }
        }
    } else {
        let mut used = vec![false; n];
        for &c in ocr_chars {
            for (j, t) in title_iter.clone().enumerate() {
                if !used[j] && t == c {
                    used[j] = true;
                    common += 1;
                    break;
                }
            }
        }
    }
    common
}

fn match_score_with_scorer(
    ocr_chars: &[char],
    title_chars: &[char],
    bigram_hit: f32,
    min_fuzz_target: f64,
    scorer: &mut Option<rapidfuzz::fuzz::RatioBatchComparator<char>>,
) -> f32 {
    let m = ocr_chars.len();
    let n = title_chars.len();
    let scorer = scorer.get_or_insert_with(|| {
        rapidfuzz::fuzz::RatioBatchComparator::new(ocr_chars.iter().copied())
    });
    let mut best_fuzz = 0.0f64;
    let mut cutoff = (min_fuzz_target - BOUND_EPS).max(0.0);
    if m >= n {
        if let Some(s) = scorer.similarity_with_args(
            title_chars.iter().copied(),
            &rapidfuzz::fuzz::Args::default().score_cutoff(cutoff),
        ) {
            best_fuzz = s;
        }
    } else {
        let w_lo = m.saturating_sub(FUZZ_WINDOW_SLACK).max(1);
        let w_hi = (m + FUZZ_WINDOW_SLACK).min(n);
        for w in w_lo..=w_hi {
            for win in title_chars.windows(w) {
                let args = rapidfuzz::fuzz::Args::default().score_cutoff(cutoff);
                if let Some(s) = scorer.similarity_with_args(win.iter().copied(), &args) {
                    if s > best_fuzz {
                        best_fuzz = s;
                        cutoff = cutoff.max(s - BOUND_EPS);
                    }
                }
            }
        }
    }
    let fuzz_score = best_fuzz as f32;
    if fuzz_score >= FUZZ_MATCH {
        bigram_hit.max(fuzz_score)
    } else {
        bigram_hit
    }
}

/// OCR 序列對完整標題的覆蓋分數（[0.0, 1.0]）：結合字組命中率與不對稱防護的 rapidfuzz 視窗比對
pub(crate) fn match_score(
    ocr_chars: &[char],
    ocr_bigrams: &[(char, char)],
    title_chars: &[char],
    title_bigrams: &[(char, char)],
) -> f32 {
    if ocr_bigrams.is_empty() || title_chars.is_empty() {
        return 0.0;
    }
    let bigram_hit = ocr_bigrams
        .iter()
        .filter(|g| title_bigrams.contains(g))
        .count() as f32
        / ocr_bigrams.len() as f32;
    let m = ocr_chars.len();
    let n = title_chars.len();
    // 防護不對稱膨脹：OCR 若比完整標題長超過容許誤差，不可把短標題當成子字串硬湊高分
    if m > n + FUZZ_WINDOW_SLACK {
        return bigram_hit;
    }
    let w_lo = if m >= n {
        n
    } else {
        m.saturating_sub(FUZZ_WINDOW_SLACK).max(1)
    };
    let need = (FUZZ_MATCH as f64).max(bigram_hit as f64);
    let common = common_chars_count(ocr_chars, title_chars.iter().copied(), n);
    let ub = (2 * common) as f64 / (m + w_lo) as f64;
    if ub + BOUND_EPS < need {
        return bigram_hit;
    }
    let mut scorer = None;
    match_score_with_scorer(ocr_chars, title_chars, bigram_hit, need, &mut scorer)
}

/// OCR 文字屬於哪一段：OCR 的字組（兩字一組）有多少比例出現在某段的某一行標題裡（≥60%）
pub fn which_segment(ocr: &str, titles: &Titles) -> Option<(usize, f32)> {
    which_line(ocr, titles).map(|(n, _, hit)| (n, hit))
}

/// 同 `which_segment`，另外回傳對到這段的第幾行標題（從 0 起，照文稿順序）。
/// 用來判斷一個節目區塊有沒有播到這段最後的標題（開場提要只念第一條）
pub fn which_line(ocr: &str, titles: &Titles) -> Option<(usize, usize, f32)> {
    let ocr_chars = norm(ocr);
    let a = bigrams(&ocr_chars);
    if a.len() < 6 {
        return None;
    }
    let m = ocr_chars.len();
    let mut ocr_mask = 0u64;
    for &c in &ocr_chars {
        ocr_mask |= char_bit(c);
    }
    let mut scorer: Option<rapidfuzz::fuzz::RatioBatchComparator<char>> = None;
    let mut best: Option<(usize, usize, f32)> = None;
    for (n, lines) in titles {
        for (i, t) in lines.iter().enumerate() {
            let Some(&(first, _)) = t.first() else {
                continue;
            };
            let bigram_hit = a.iter().filter(|g| t.contains(g)).count() as f32 / a.len() as f32;
            let t_len = t.len() + 1;
            let hit = if m > t_len + FUZZ_WINDOW_SLACK {
                bigram_hit
            } else {
                let w_lo = if m >= t_len {
                    t_len
                } else {
                    m.saturating_sub(FUZZ_WINDOW_SLACK).max(1)
                };
                let need = (FUZZ_MATCH as f64)
                    .max(bigram_hit as f64)
                    .max(best.map_or(0.0, |b| b.2 as f64));
                let t_iter = std::iter::once(first).chain(t.iter().map(|&(_, c)| c));
                // O(t_len) 快速上界：標題裡連位元遮罩都沒命中的字必不在共同字元內
                let mask_hits = t_iter
                    .clone()
                    .filter(|&c| (ocr_mask & char_bit(c)) != 0)
                    .count();
                let mask_ub = (2 * mask_hits.min(m)) as f64 / (m + w_lo) as f64;
                if mask_ub + BOUND_EPS < need {
                    bigram_hit
                } else {
                    let common = common_chars_count(&ocr_chars, t_iter.clone(), t_len);
                    let ub = (2 * common) as f64 / (m + w_lo) as f64;
                    if ub + BOUND_EPS < need {
                        bigram_hit
                    } else {
                        let t_chars: Vec<char> = t_iter.collect();
                        match_score_with_scorer(&ocr_chars, &t_chars, bigram_hit, need, &mut scorer)
                    }
                }
            };
            if best.is_none_or(|b| hit > b.2) {
                best = Some((*n, i, hit));
                if hit >= 1.0 {
                    return best;
                }
            }
        }
    }
    best.filter(|b| b.2 >= BIGRAM_MATCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOOL_FORMAT: &str = "\u{feff}第一段\n\n川普關稅大棒再揮向盟友【關鍵時刻】20261022-1張炤和\n\n日本首相急訪白宮談判破局\n韓國半導體出口雪上加霜\n=======\n川普YT標題不該算進第一段的文字\n第二段\n\n伊朗忍者部隊潛入以色列境內\nhttps://youtu.be/xxxx\n短\n=======\n全集\n\n(00:00:00)Part1：川普關稅大棒再揮向盟友\n";

    #[test]
    fn parses_tool_output_format() {
        let t = parse_titles(TOOL_FORMAT);
        assert_eq!(t.keys().copied().collect::<Vec<_>>(), [1, 2]);
        assert_eq!(t[&1].len(), 3, "分隔線後的 YT 標題不算");
        assert_eq!(t[&2].len(), 1, "網址、太短的行不算");
        // 「【」後面的節目名稱不算
        assert!(!t[&1][0].contains(&('關', '鍵')));
    }

    #[test]
    fn parses_numbered_format_and_stops_at_full_episode() {
        let t = parse_titles("1.\n中國辦公大樓大量空置\n2．\n重慶南方國際大樓空置危機\n第3段\n上海夜景大樓空置問題\n全集\n第四段\n不該讀到的第四段標題文字\n");
        assert_eq!(t.keys().copied().collect::<Vec<_>>(), [1, 2, 3]);
        assert!(parse_titles("10.\n超過九的編號不是段落標記喔\n").is_empty());
    }

    #[test]
    fn header_without_links_is_not_the_end() {
        // 直播當下檔頭的 YT 連結都還沒填：「全集 」trim 後就是「全集」，不能當成文稿結尾
        let t = parse_titles("20261026關鍵標題1-6\r\n\r\n串一 \r\n串二 \r\n\r\n全集 \r\n=======\r\n\r\n第一段\r\n\r\n最狠選舉操盤手川普預告轟伊朗逼烏俄和談\r\n=======\r\n第二段\r\n\r\n徐佳青涉貪卻獲邀僑委晚宴高歌逐桌敬酒\r\n=======\r\n全集\r\n\r\n(00:00:00)Part1：不該讀到的全集章節標題文字\r\n");
        assert_eq!(t.keys().copied().collect::<Vec<_>>(), [1, 2]);
        assert_eq!(t[&2].len(), 1, "結尾的全集章節不算");
    }

    #[test]
    fn norm_halfwidth_lower_and_strip_punct() {
        assert_eq!(
            norm("ＡＢｃ１２！ 中文，Ok"),
            "abc12中文ok".chars().collect::<Vec<_>>()
        );
    }

    #[test]
    fn ocr_text_matches_segment() {
        let t = parse_titles(TOOL_FORMAT);
        // OCR 常漏字、多雜訊，只要 60% 字組對得上就算
        assert_eq!(
            which_segment("日本首相急訪白宮談判破局", &t).map(|x| x.0),
            Some(1)
        );
        assert_eq!(
            which_segment("伊朗忍者部隊潛入以色列境內", &t).map(|x| x.0),
            Some(2)
        );
        assert_eq!(
            which_segment("伊朗忍者部隊潛入以色到境乃", &t).map(|x| x.0),
            Some(2)
        );
        assert_eq!(which_segment("完全無關的廣告文字內容在這裡", &t), None);
        assert_eq!(which_segment("太短", &t), None);
        assert_eq!(
            which_line("韓國半導體出口雪上加霜", &t).map(|x| (x.0, x.1)),
            Some((1, 2)),
            "第 1 段第 3 行"
        );
    }

    #[test]
    fn char_map_is_strictly_sorted_and_non_trivial() {
        assert!(CHAR_MAP.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(CHAR_MAP.iter().all(|(k, v)| k != v));
    }

    #[test]
    fn norm_unifies_variants_and_simplified_chars() {
        assert_eq!(norm("台灣臺北"), norm("台灣台北"));
        assert_eq!(norm("裏頭內裡"), norm("裡頭內裏"));
        assert_eq!(norm("爲何作為於此于此"), norm("為何作為於此於此"));
        assert_eq!(norm("戰綫視線"), norm("戰線視線"));
        assert_eq!(
            norm("国党湾这会对说进经时开关专电视导报议战军机发"),
            norm("國黨灣這會對說進經時開關專電視導報議戰軍機發")
        );
    }

    #[test]
    fn fuzzy_matches_typos_on_short_and_truncated_titles() {
        let t = parse_titles(
            "第一段\n河口湖殺人頭七破案丈夫員工成刺客跨海殺妻台日攜手偵辦\n=======\n第二段\n川普關稅大棒再揮向盟友歐洲日韓急赴白宮談判\n",
        );
        // 截斷短標題（8 字）帶 2 個 OCR 錯字（bigram 只有 3/7=0.43 < 0.60），rapidfuzz 仍應命中
        assert_eq!(which_segment("河口湖殺入頭士破", &t).map(|x| x.0), Some(1));
        // 7 字最低門檻帶 2 個錯字（潛入以色到境乃）
        let t2 = parse_titles(TOOL_FORMAT);
        assert_eq!(which_segment("潛入以色到境乃", &t2).map(|x| x.0), Some(2));
        // 異體字 + 簡體字 + 錯字混用
        assert_eq!(
            which_segment("川普关税大棒再挥向盟友欧洲日韩", &t).map(|x| x.0),
            Some(2)
        );
        // 6 字以下（< 6 bigrams）仍回傳 None
        assert_eq!(which_segment("河口湖殺人頭", &t), None);
    }

    #[test]
    fn adversarial_similar_titles_are_rejected() {
        let t = parse_titles(
            "第一段\n河口湖殺人頭七破案？丈夫員工成「刺客」跨海殺妻.台日攜手偵辦揭暗黑產業鏈！？\n=======\n第二段\n川普關稅大棒再揮向盟友歐洲日韓急赴白宮談判破局\n",
        );
        assert_eq!(
            which_segment(
                "河口湖事件井女踏上死亡之旅秘辛曝!新婚丈夫佈局派出冷血女刺客跨海殺妻!?",
                &t
            ),
            None
        );
        assert_eq!(which_segment("河口湖事件井女", &t), None);
        assert_eq!(which_segment("日本首相在東京發表最新演說內容", &t), None);
        // 短標題被塞進長無關 OCR 中，不可因不對稱 partial_ratio 誤判
        let short_t = parse_titles("第一段\n日本首相訪白宮\n");
        assert_eq!(
            which_segment(
                "完全無關的廣告文字日本首相訪白宮後面還有很多不相干的內容",
                &short_t
            ),
            None
        );
        // 空 bigram 列表不恐慌
        let mut empty_t = Titles::new();
        empty_t.insert(1, vec![Vec::new()]);
        assert_eq!(which_line("日本首相急訪白宮談判破局", &empty_t), None);
    }

    fn unpruned_match_score(
        ocr_chars: &[char],
        ocr_bigrams: &[(char, char)],
        title_chars: &[char],
        title_bigrams: &[(char, char)],
    ) -> f32 {
        if ocr_bigrams.is_empty() || title_chars.is_empty() {
            return 0.0;
        }
        let bigram_hit = ocr_bigrams
            .iter()
            .filter(|g| title_bigrams.contains(g))
            .count() as f32
            / ocr_bigrams.len() as f32;
        let m = ocr_chars.len();
        let n = title_chars.len();
        if m > n + FUZZ_WINDOW_SLACK {
            return bigram_hit;
        }
        let scorer = rapidfuzz::fuzz::RatioBatchComparator::new(ocr_chars.iter().copied());
        let fuzz_score = if m >= n {
            scorer.similarity(title_chars.iter().copied()) as f32
        } else {
            let w_lo = m.saturating_sub(FUZZ_WINDOW_SLACK).max(1);
            let w_hi = (m + FUZZ_WINDOW_SLACK).min(n);
            let mut best_fuzz = 0.0f64;
            for w in w_lo..=w_hi {
                for win in title_chars.windows(w) {
                    best_fuzz = best_fuzz.max(scorer.similarity(win.iter().copied()));
                }
            }
            best_fuzz as f32
        };
        if fuzz_score >= FUZZ_MATCH {
            bigram_hit.max(fuzz_score)
        } else {
            bigram_hit
        }
    }

    fn unpruned_which_line(ocr: &str, titles: &Titles) -> Option<(usize, usize, f32)> {
        let ocr_chars = norm(ocr);
        let a = bigrams(&ocr_chars);
        if a.len() < 6 {
            return None;
        }
        let mut best: Option<(usize, usize, f32)> = None;
        for (n, lines) in titles {
            for (i, t) in lines.iter().enumerate() {
                let &(first, _) = t.first()?;
                let t_chars: Vec<char> = std::iter::once(first)
                    .chain(t.iter().map(|&(_, c)| c))
                    .collect();
                let hit = unpruned_match_score(&ocr_chars, &a, &t_chars, t);
                if best.is_none_or(|b| hit > b.2) {
                    best = Some((*n, i, hit));
                }
            }
        }
        best.filter(|b| b.2 >= BIGRAM_MATCH)
    }

    #[test]
    fn pruned_matching_is_identical_to_unpruned_reference() {
        let script = "\
第一段
川普關稅大棒再揮向盟友歐洲日韓急赴白宮談判破局
日本首相急訪白宮談判破局高市早苗危機處理
韓國半導體出口雪上加霜三星股價重挫
=======
第二段
河口湖殺人頭七破案？丈夫員工成「刺客」跨海殺妻.台日攜手偵辦揭暗黑產業鏈！？
日本富士山河口湖驚傳命案警方全力追緝嫌犯
=======
第三段
伊朗忍者部隊潛入以色列境內中東局勢全面升溫
美軍航母戰鬥群進駐波斯灣嚴陣以待
=======
";
        let titles = parse_titles(script);
        let samples = [
            "川普關稅大棒再揮向盟友歐洲日韓急赴白宮談判破局",
            "川普关税大棒再挥向盟友",
            "河口湖殺入頭士破",
            "河口湖事件井女踏上死亡之旅秘辛曝!新婚丈夫佈局派出冷血女刺客跨海殺妻!?",
            "潛入以色到境乃",
            "韓國半導體出口雪上加霜",
            "完全無關的廣告文字在這裡出現",
            "日本首相在東京發表最新演說",
            "三星股價重挫韓國半導體出口雪上",
            "臺日攜手偵辦揭暗黑產業鏈",
        ];
        for s in samples {
            assert_eq!(
                which_line(s, &titles),
                unpruned_which_line(s, &titles),
                "ocr={s}"
            );
            let oc = norm(s);
            let ob = bigrams(&oc);
            for lines in titles.values() {
                for t in lines {
                    let &(first, _) = t.first().unwrap();
                    let tc: Vec<char> = std::iter::once(first)
                        .chain(t.iter().map(|&(_, c)| c))
                        .collect();
                    assert_eq!(
                        match_score(&oc, &ob, &tc, t).to_bits(),
                        unpruned_match_score(&oc, &ob, &tc, t).to_bits(),
                        "pair ocr={s}"
                    );
                }
            }
        }

        // 隨機序列（含重覆字元、長度 7..=80，涵蓋 n > 64 路徑）比對 100 組
        let alphabet: Vec<char> = "甲乙丙丁戊己庚辛壬癸子丑寅卯辰巳".chars().collect();
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = |lim: usize| -> usize {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 32) as usize) % lim
        };
        for case in 0..100 {
            let m = 7 + next(25);
            let n = 7 + next(75);
            let tc: Vec<char> = (0..n).map(|_| alphabet[next(alphabet.len())]).collect();
            let mut oc: Vec<char> = if case % 3 == 0 {
                // 從 title 抽子串再改 0..=3 字，確保測到接近門檻的臨界值
                let start = next(n.saturating_sub(6).max(1));
                let take = m.min(n - start);
                let mut v = tc[start..start + take].to_vec();
                while v.len() < m {
                    v.push(alphabet[next(alphabet.len())]);
                }
                for _ in 0..next(4) {
                    let pos = next(v.len());
                    v[pos] = alphabet[next(alphabet.len())];
                }
                v
            } else {
                (0..m).map(|_| alphabet[next(alphabet.len())]).collect()
            };
            let ob = bigrams(&oc);
            let tb = bigrams(&tc);
            assert_eq!(
                match_score(&oc, &ob, &tc, &tb).to_bits(),
                unpruned_match_score(&oc, &ob, &tc, &tb).to_bits(),
                "random case {case}"
            );
            oc.clear();
        }
    }

    #[test]
    fn titles_matching_benchmark_vs_unpruned() {
        let realistic_script = "\
第一段
川普關稅大棒再揮向盟友歐洲日韓急赴白宮談判破局
日本首相急訪白宮談判破局高市早苗危機處理
韓國半導體出口雪上加霜三星股價重挫
北美自由貿易協定面臨重組危機墨西哥強烈反彈
=======
第二段
河口湖殺人頭七破案丈夫員工成刺客跨海殺妻台日攜手偵辦
富士山周邊旅館業者加強夜間巡邏觀光客憂心
日本警視廳公布監視器畫面跨國追緝幕後主謀
山梨縣警方成立專案小組釐清保險金動機
=======
第三段
伊朗忍者部隊潛入以色列境內中東局勢全面升溫
美軍航母戰鬥群進駐波斯灣嚴陣以待
葉門胡塞武裝發射多枚反艦飛彈紅海航運受阻
以色列防空系統攔截無人機群特拉維夫拉響警報
=======
第四段
中國經濟通縮壓力加劇房地產債務危機延燒二線城市
上海商業辦公大樓空置率飆升外資企業陸續撤離
北京當局緊急推出消費補貼政策市場反應冷淡
地方政府債務雪球越滾越大基建工程停擺
=======
第五段
烏克蘭無人機群長途奔襲俄羅斯煉油廠烈焰沖天
北約高峰會討論防空系統援助方案歐洲各國分歧
俄軍裝甲部隊在頓涅茨克遭遇猛烈伏擊損失慘重
黑海穀物走廊安全協議談判陷入僵局
=======
第六段
台灣半導體供應鏈加速全球佈局熊本廠二期動土
人工智慧晶片需求暴增輝達市值再創歷史新高
先進封裝產能供不應求設備大廠訂單排到明年
綠能發電與電網韌性成產業投資焦點
=======
";
        let titles = parse_titles(realistic_script);
        let samples: Vec<&str> = [
            "川普關稅大棒再揮向盟友歐洲",
            "完全不相關的廣告宣傳文案這裡什麼字都沒有對到",
            "河口湖殺入頭士破",
            "廣告時間馬上回來請鎖定關鍵時刻精彩內容",
            "台灣半導體供應鏈加速全球佈局",
            "棚內來賓熱烈討論最新國際局勢與經濟變化",
        ]
        .into_iter()
        .cycle()
        .take(1500)
        .collect();

        let t0 = std::time::Instant::now();
        for &s in &samples {
            std::hint::black_box(unpruned_which_line(s, &titles));
        }
        let unpruned_dt = t0.elapsed();

        let t1 = std::time::Instant::now();
        for &s in &samples {
            std::hint::black_box(which_line(s, &titles));
        }
        let pruned_dt = t1.elapsed();

        let speedup = unpruned_dt.as_secs_f64() / pruned_dt.as_secs_f64().max(1e-9);
        println!(
            "titles::which_line benchmark (1500x 24 lines): unpruned={:.2}ms pruned={:.2}ms speedup={speedup:.2}x",
            unpruned_dt.as_secs_f64() * 1000.0,
            pruned_dt.as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn parse_titles_supports_up_to_ten_segments() {
        let doc = "\
第七段
第七段這是一條很長很長的測試標題一
=======
第8段
第八段這是一條很長很長的測試標題二
=======
第十段
第十段這是一條很長很長的測試標題三
=======
全集
";
        let t = parse_titles(doc);
        assert!(t.contains_key(&7) && t.contains_key(&8) && t.contains_key(&10));
    }
}

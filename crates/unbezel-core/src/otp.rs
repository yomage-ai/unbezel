//! Platform-neutral SMS one-time passcode (OTP) extractor shared across Android, iOS, and desktop.

/// Parsed SMS verification code and optional sender tag (e.g. `招商银行` from `【招商银行】`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedOtp {
    pub code: String,
    pub sender: Option<String>,
}

const CN_KEYWORDS: &[&str] = &[
    "验证码",
    "校验码",
    "动态码",
    "安全码",
    "登录码",
    "登陆码",
    "确认码",
    "随机码",
    "认证码",
    "短信码",
    "核验码",
    "授权码",
    "交易码",
    "动态口令",
    "短信口令",
    "动态密码",
    "一次性密码",
    "临时密码",
];

const EN_KEYWORDS: &[&str] = &[
    "verification code",
    "security code",
    "login code",
    "sign-in code",
    "signin code",
    "passcode",
    "one-time code",
    "one-time password",
    "one time code",
    "one time password",
    "authentication code",
    "auth code",
    "confirmation code",
    "confirm code",
    "verify code",
    "access code",
    "account code",
    "two-factor",
    "2-factor",
    "pin code",
    "otp",
    "2fa",
    "mfa",
];

const MAX_NUMERIC_KEYWORD_DISTANCE: usize = 40;

const EXCLUDED_BEFORE: &[&str] = &[
    "尾号", "卡号", "账号", "账户", "户号", "单号", "订单", "运单", "编号", "取件码", "提货码",
    "热线", "电话", "致电", "拨打", "客服", "详询", "详咨", "咨询", "消费", "支出", "转入",
    "转出", "收入", "金额", "余额", "充值", "欠费", "话费", "满", "减", "约", "rmb", "cny",
    "usd", "hkd", "ending in", "ending", "last 4", "card", "acct", "order", "order #", "ref",
    "ref #", "pickup", "parcel", "package", "call", "dial", "tel", "¥", "￥", "$",
];

const EXCLUDED_AFTER: &[&str] = &[
    "元", "块", "万元", "美元", "港币", "分钟", "分内", "秒", "小时", "天", "日", "月", "年",
    "号", "折", "件", "笔", "次", "条", "%", "℃", "°", "gb", "mb", "kb", "km", "kg", "min",
    "mins", "minute", "minutes", "sec", "secs", "second", "seconds", "hour", "hours", "day",
    "days",
];

#[derive(Debug, Clone)]
struct Candidate {
    code: String,
    start: usize,
    end: usize,
    numeric: bool,
}

/// Extracts an SMS verification code from raw Chinese or English SMS/notification text.
///
/// Requires an explicit OTP keyword so parcel pickup codes, bank balances, card suffixes,
/// and phone numbers are never misidentified as verification codes.
#[must_use]
pub fn extract_sms_otp(raw: &str) -> Option<ExtractedOtp> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return None;
    }

    let chars: Vec<char> = trimmed.chars().map(normalize_char).collect();
    let lower: Vec<char> = chars.iter().map(char::to_ascii_lowercase).collect();

    let (sender, sender_spans) = extract_sender_and_spans(&chars);
    let url_spans = find_url_spans(&lower);

    let keyword_spans = find_keyword_spans(&lower, &sender_spans, &url_spans);
    if keyword_spans.is_empty() {
        return None;
    }

    let candidates = collect_candidates(&chars, &lower, &sender_spans, &url_spans, &keyword_spans);
    let best = candidates
        .into_iter()
        .min_by_key(|cand| score_candidate(cand, &keyword_spans))?;

    let safe_sender = sender.filter(|label| sender_is_safe_for_code(label, &best.code));
    Some(ExtractedOtp {
        code: best.code,
        sender: safe_sender,
    })
}

fn sender_is_safe_for_code(label: &str, code: &str) -> bool {
    let norm_label: String = label.chars().map(normalize_char).collect();
    let lower_label = norm_label.to_ascii_lowercase();
    let lower_code = code.to_ascii_lowercase();
    if !lower_code.is_empty() && lower_label.contains(&lower_code) {
        return false;
    }
    let compact_label: String = lower_label
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    if !lower_code.is_empty() && compact_label.contains(&lower_code) {
        return false;
    }
    // Reject sender labels carrying 4+ consecutive digits (could embed an OTP or sensitive code).
    let mut digit_run = 0usize;
    for ch in norm_label.chars() {
        if ch.is_ascii_digit() {
            digit_run += 1;
            if digit_run >= 4 {
                return false;
            }
        } else if !matches!(ch, '-' | ' ') {
            digit_run = 0;
        }
    }
    true
}

fn normalize_char(c: char) -> char {
    match c {
        '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
        'Ａ'..='Ｚ' => char::from_u32(c as u32 - 'Ａ' as u32 + 'A' as u32).unwrap_or(c),
        'ａ'..='ｚ' => char::from_u32(c as u32 - 'ａ' as u32 + 'a' as u32).unwrap_or(c),
        '\u{3000}' | '\u{00A0}' => ' ',
        other => other,
    }
}

fn extract_sender_and_spans(chars: &[char]) -> (Option<String>, Vec<(usize, usize)>) {
    let mut spans = Vec::new();
    let mut sender: Option<String> = None;
    let mut i = 0;

    while i < chars.len() {
        let close = match chars[i] {
            '【' => Some('】'),
            '[' => Some(']'),
            _ => None,
        };
        if let Some(end_ch) = close
            && let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == end_ch)
        {
            let close_idx = i + 1 + rel_end;
            let inner: String = chars[i + 1..close_idx].iter().collect();
            let clean = inner.trim();
            let at_edge = i <= 2 || close_idx + 3 >= chars.len();
            if at_edge && is_valid_sender(clean) {
                spans.push((i, close_idx + 1));
                if sender.is_none() {
                    sender = Some(clean.to_owned());
                }
            }
            i = close_idx + 1;
            continue;
        }
        i += 1;
    }

    (sender, spans)
}

fn is_valid_sender(s: &str) -> bool {
    let count = s.chars().count();
    if count == 0 || count > 24 {
        return false;
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    !lower.contains("http") && !lower.contains("://") && !lower.contains("www.")
}

fn find_url_spans(lower: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let prefixes: &[&[char]] = &[
        &['h', 't', 't', 'p', ':', '/', '/'],
        &['h', 't', 't', 'p', 's', ':', '/', '/'],
        &['w', 'w', 'w', '.'],
    ];
    let mut i = 0;
    while i < lower.len() {
        if prefixes.iter().any(|p| starts_with_at(lower, i, p)) {
            let mut end = i;
            while end < lower.len() && !is_url_terminator(lower[end]) {
                end += 1;
            }
            spans.push((i, end));
            i = end;
        } else {
            i += 1;
        }
    }
    spans
}

fn is_url_terminator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '，' | '。' | '；' | '！' | '？' | '）' | ')' | '】' | ']')
}

fn overlaps_any(start: usize, end: usize, spans: &[(usize, usize)]) -> bool {
    spans.iter().any(|&(s, e)| start < e && s < end)
}

fn starts_with_at(haystack: &[char], idx: usize, needle: &[char]) -> bool {
    haystack
        .get(idx..idx + needle.len())
        .is_some_and(|slice| slice == needle)
}

fn find_keyword_spans(
    lower: &[char],
    sender_spans: &[(usize, usize)],
    url_spans: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();

    for kw in CN_KEYWORDS {
        let pat: Vec<char> = kw.chars().collect();
        let mut i = 0;
        while i + pat.len() <= lower.len() {
            if starts_with_at(lower, i, &pat) {
                let end = i + pat.len();
                if !overlaps_any(i, end, sender_spans) && !overlaps_any(i, end, url_spans) {
                    spans.push((i, end));
                }
                i = end;
            } else {
                i += 1;
            }
        }
    }

    for kw in EN_KEYWORDS {
        let pat: Vec<char> = kw.chars().collect();
        let mut i = 0;
        while i + pat.len() <= lower.len() {
            if starts_with_at(lower, i, &pat) {
                let end = i + pat.len();
                let before_ok = i == 0 || !lower[i - 1].is_ascii_alphanumeric();
                let last_is_alnum = pat.last().is_some_and(char::is_ascii_alphanumeric);
                let after_ok =
                    !last_is_alnum || end == lower.len() || !lower[end].is_ascii_alphanumeric();
                if before_ok
                    && after_ok
                    && !overlaps_any(i, end, sender_spans)
                    && !overlaps_any(i, end, url_spans)
                {
                    spans.push((i, end));
                }
                i = end;
            } else {
                i += 1;
            }
        }
    }

    spans
}

fn collect_candidates(
    chars: &[char],
    lower: &[char],
    sender_spans: &[(usize, usize)],
    url_spans: &[(usize, usize)],
    keyword_spans: &[(usize, usize)],
) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut i = 0;

    while i < chars.len() {
        if overlaps_any(i, i + 1, sender_spans) || overlaps_any(i, i + 1, url_spans) {
            i += 1;
            continue;
        }

        // Google style `G-123456`
        if matches!(chars[i], 'G' | 'g')
            && (i == 0 || !chars[i - 1].is_ascii_alphanumeric())
            && chars.get(i + 1) == Some(&'-')
            && i + 8 <= chars.len()
            && chars[i + 2..i + 8].iter().all(char::is_ascii_digit)
            && !chars.get(i + 8).is_some_and(char::is_ascii_alphanumeric)
        {
            let code: String = chars[i + 2..i + 8].iter().collect();
            if is_near_keyword(i, i + 8, keyword_spans, MAX_NUMERIC_KEYWORD_DISTANCE)
                && !is_excluded_context(chars, lower, i, i + 8, &code, true, keyword_spans)
            {
                out.push(Candidate {
                    code,
                    start: i,
                    end: i + 8,
                    numeric: true,
                });
            }
            i += 8;
            continue;
        }

        // Grouped 6-digit OTPs such as `123-456` or `123 456`.
        if chars[i].is_ascii_digit()
            && (i == 0 || !chars[i - 1].is_ascii_alphanumeric())
            && i + 7 <= chars.len()
            && chars[i..i + 3].iter().all(char::is_ascii_digit)
            && matches!(chars[i + 3], '-' | ' ')
            && chars[i + 4..i + 7].iter().all(char::is_ascii_digit)
            && !chars.get(i + 7).is_some_and(char::is_ascii_alphanumeric)
            && chars.get(i + 7) != Some(&'-')
            && (i == 0 || chars[i - 1] != '-')
        {
            let mut code = String::with_capacity(6);
            code.extend(&chars[i..i + 3]);
            code.extend(&chars[i + 4..i + 7]);
            if is_near_keyword(i, i + 7, keyword_spans, MAX_NUMERIC_KEYWORD_DISTANCE)
                && !is_excluded_context(chars, lower, i, i + 7, &code, true, keyword_spans)
            {
                out.push(Candidate {
                    code,
                    start: i,
                    end: i + 7,
                    numeric: true,
                });
                i += 7;
                continue;
            }
        }

        if chars[i].is_ascii_alphanumeric() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let end = i;
            let len = end - start;
            if !(4..=8).contains(&len) {
                continue;
            }
            let token = &chars[start..end];
            if token.iter().all(char::is_ascii_digit) {
                let code: String = token.iter().collect();
                if is_near_keyword(start, end, keyword_spans, MAX_NUMERIC_KEYWORD_DISTANCE)
                    && !is_excluded_context(chars, lower, start, end, &code, true, keyword_spans)
                {
                    out.push(Candidate {
                        code,
                        start,
                        end,
                        numeric: true,
                    });
                }
            } else if is_uppercase_alnum_otp(token) && is_near_keyword(start, end, keyword_spans, 14)
            {
                let code: String = token.iter().collect();
                if !is_excluded_context(chars, lower, start, end, &code, false, keyword_spans) {
                    out.push(Candidate {
                        code,
                        start,
                        end,
                        numeric: false,
                    });
                }
            }
            continue;
        }

        i += 1;
    }

    out
}

fn is_uppercase_alnum_otp(token: &[char]) -> bool {
    let has_digit = token.iter().any(char::is_ascii_digit);
    let has_upper = token.iter().any(char::is_ascii_uppercase);
    let has_lower = token.iter().any(char::is_ascii_lowercase);
    has_digit && has_upper && !has_lower
}

fn is_near_keyword(
    start: usize,
    end: usize,
    keyword_spans: &[(usize, usize)],
    max_dist: usize,
) -> bool {
    keyword_spans
        .iter()
        .any(|&(ks, ke)| span_distance(start, end, ks, ke) <= max_dist)
}

fn span_distance(start: usize, end: usize, kw_start: usize, kw_end: usize) -> usize {
    if start >= kw_end {
        start - kw_end
    } else {
        kw_start.saturating_sub(end)
    }
}

fn is_excluded_context(
    chars: &[char],
    lower: &[char],
    start: usize,
    end: usize,
    code: &str,
    numeric: bool,
    keyword_spans: &[(usize, usize)],
) -> bool {
    // Reject tokens glued to decimals, times, dates, phone numbers, or paths,
    // while allowing label delimiters like `验证码:482910` or `code:482910`.
    if start > 0 {
        let prev = chars[start - 1];
        let prev_prev_digit = start >= 2 && chars[start - 2].is_ascii_digit();
        if prev == '-' || (matches!(prev, '.' | ':' | '/') && prev_prev_digit) {
            return true;
        }
    }
    if end < chars.len() {
        let next = chars[end];
        let next_is_digit = chars.get(end + 1).is_some_and(char::is_ascii_digit);
        if matches!(next, '.' | ':' | '/' | '-') && next_is_digit {
            return true;
        }
    }

    // Inspect prefix right before the candidate: strip any masking runs (e.g. `****1234`,
    // `••••1234`, `xxxx1234`) plus simple separators/connectors before matching financial prefixes.
    let mut prefix_end = start;
    let mut skipped_masks = 0;
    while prefix_end > 0 && skipped_masks < 16 {
        let ch = chars[prefix_end - 1];
        if matches!(ch, '*' | '•' | '·' | '×' | 'x' | 'X') || ch.is_whitespace() {
            prefix_end -= 1;
            skipped_masks += 1;
        } else {
            break;
        }
    }
    let mut skipped_connectors = 0;
    while prefix_end > 0 && skipped_connectors < 3 {
        let ch = chars[prefix_end - 1];
        if ch.is_whitespace() || matches!(ch, ':' | '：' | '为' | '是' | '（' | '(' | '#') {
            prefix_end -= 1;
            skipped_connectors += 1;
        } else {
            break;
        }
    }
    let prefix_start = prefix_end.saturating_sub(12);
    let prefix: String = lower[prefix_start..prefix_end].iter().collect();
    for word in EXCLUDED_BEFORE {
        if let Some(head) = prefix.strip_suffix(word) {
            let word_ascii =
                word.is_ascii() && word.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
            let boundary_ok = !word_ascii
                || head.chars().last().is_none_or(|c| !c.is_ascii_alphanumeric());
            if boundary_ok {
                return true;
            }
        }
    }

    // Inspect suffix right after the candidate (skipping optional spaces).
    let mut suffix_start = end;
    while suffix_start < chars.len() && chars[suffix_start].is_whitespace() {
        suffix_start += 1;
    }
    let suffix_end = (suffix_start + 10).min(chars.len());
    let suffix: String = lower[suffix_start..suffix_end].iter().collect();
    for word in EXCLUDED_AFTER {
        if let Some(rest) = suffix.strip_prefix(word) {
            let word_ascii = word.is_ascii();
            let boundary_ok = !word_ascii
                || rest
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_ascii_alphanumeric());
            if boundary_ok {
                return true;
            }
        }
    }

    // Reject well-known 5-digit Chinese service hotlines when not immediately adjacent to a keyword.
    if numeric && code.len() == 5 && is_known_service_hotline(code) {
        let min_dist = keyword_spans
            .iter()
            .map(|&(ks, ke)| span_distance(start, end, ks, ke))
            .min()
            .unwrap_or(usize::MAX);
        if min_dist > 6 {
            return true;
        }
    }

    false
}

fn is_known_service_hotline(code: &str) -> bool {
    matches!(code, "10086" | "10010" | "10000" | "12306" | "12315" | "12345")
        || code.starts_with("955")
        || code.starts_with("951")
        || code.starts_with("950")
}

fn score_candidate(cand: &Candidate, keyword_spans: &[(usize, usize)]) -> (isize, usize) {
    let mut best_dist = isize::MAX;
    for &(ks, ke) in keyword_spans {
        let d = if cand.start >= ke {
            (cand.start - ke).cast_signed()
        } else if ks >= cand.end {
            // Slight bias toward codes following the keyword when equidistant.
            (ks - cand.end).cast_signed() + 2
        } else {
            0
        };
        if d < best_dist {
            best_dist = d;
        }
    }

    let length_bias: isize = if cand.numeric {
        match cand.code.len() {
            6 => -4,
            4 => -2,
            _ => -1,
        }
    } else {
        4
    };

    (best_dist.saturating_add(length_bias), cand.start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_chinese_bank_and_app_otps() {
        let cases = [
            (
                "【招商银行】您尾号1234的银行卡验证码为839201，5分钟内有效，请勿告知他人。如有疑问致电95555。",
                "839201",
                Some("招商银行"),
            ),
            (
                "【阿里云】验证码：482910，您正在登录控制台，有效期15分钟。",
                "482910",
                Some("阿里云"),
            ),
            (
                "【腾讯科技】492817（微信登录验证码，请完成验证），如非本人操作，请忽略本短信。",
                "492817",
                Some("腾讯科技"),
            ),
            (
                "[美团] 6352 您的登录验证码，10分钟内有效。",
                "6352",
                Some("美团"),
            ),
            (
                "您的验证码是 194827。请勿向任何人泄露。【工商银行】",
                "194827",
                Some("工商银行"),
            ),
            (
                "【银行】您于2026年12月20日消费1000.00元，动态码：774102，勿泄露。",
                "774102",
                Some("银行"),
            ),
            (
                "【京东】尊敬的用户，您本次登录的校验码为: 334912 (10分钟内有效)",
                "334912",
                Some("京东"),
            ),
            (
                "【中国移动】短信随机码９０８１７２，请在5分钟内输入。",
                "908172",
                Some("中国移动"),
            ),
            (
                "【某服务】您的动态密码为A7K92B，请于5分钟内使用。",
                "A7K92B",
                Some("某服务"),
            ),
            (
                "【银行】验证码:482910，请于5分钟内输入。",
                "482910",
                Some("银行"),
            ),
        ];

        for (sms, expected_code, expected_sender) in cases {
            let extracted = extract_sms_otp(sms).unwrap_or_else(|| panic!("missed OTP in: {sms}"));
            assert_eq!(extracted.code, expected_code, "sms={sms}");
            assert_eq!(extracted.sender.as_deref(), expected_sender, "sms={sms}");
        }
    }

    #[test]
    fn extracts_english_and_grouped_otps() {
        let cases = [
            ("G-582910 is your Google verification code.", "582910"),
            (
                "Your Apple Account verification code is: 123-456. Don't share it.",
                "123456",
            ),
            ("Your Apple Account code is: 482 910.", "482910"),
            (
                "Use 918273 as your GitHub two-factor authentication code.",
                "918273",
            ),
            ("Your OpenAI API verification code is: 748291", "748291"),
            ("123456 is your AWS OTP. Valid for 10 minutes.", "123456"),
            ("Your login passcode is 552019.", "552019"),
            ("Your verification code:482910", "482910"),
            (
                "Your verification code is: 849201\n\n@example.com #849201",
                "849201",
            ),
        ];

        for (sms, expected_code) in cases {
            let extracted = extract_sms_otp(sms).unwrap_or_else(|| panic!("missed OTP in: {sms}"));
            assert_eq!(extracted.code, expected_code, "sms={sms}");
        }
    }

    #[test]
    fn rejects_non_otp_and_false_positive_numbers() {
        let negatives = [
            "【顺丰速运】您的快件已到菜鸟驿站，取件码 12-3-4567，请及时领取。",
            "【招商银行】您尾号1234的储蓄卡于12月20日消费2560.00元，余额12800.50元。",
            "【中国联通】您的话费余额已不足10元，请拨打10010充值。",
            "Hi, my phone number is 13812345678, call me at 18:30.",
            "验证码已过期，请重新获取。",
            "【银行】如未收到验证码请致电95555或4008823823。",
            "【银行】验证码请勿泄露，尾号8899的卡片已于2026年12月20日12:30绑定成功。",
            "Your code will expire in 10 minutes. Visit https://example.com/123456",
            "Your pickup code is 482910",
            "Your verification code has expired. Card ending in 1234.",
            "Your verification code has expired. Card ending in ****1234.",
            "【银行】验证码已过期，尾号****1234的卡片请妥善保管。",
            "Order #847291 has shipped.",
        ];

        for sms in negatives {
            assert_eq!(
                extract_sms_otp(sms),
                None,
                "unexpected OTP match for: {sms}"
            );
        }
    }

    #[test]
    fn sanitizes_sender_labels_containing_otp_or_digits() {
        let numeric = extract_sms_otp("【登录码482910】您的验证码为482910").unwrap();
        assert_eq!(numeric.code, "482910");
        assert_eq!(numeric.sender, None);

        let grouped = extract_sms_otp("[Code 482-910] Your verification code is 482910").unwrap();
        assert_eq!(grouped.code, "482910");
        assert_eq!(grouped.sender, None);

        let alnum = extract_sms_otp("[OTP AB93K2] Your verification code is AB93K2").unwrap();
        assert_eq!(alnum.code, "AB93K2");
        assert_eq!(alnum.sender, None);

        let clean = extract_sms_otp("【招商银行】您的登录验证码为482910").unwrap();
        assert_eq!(clean.code, "482910");
        assert_eq!(clean.sender.as_deref(), Some("招商银行"));
    }
}

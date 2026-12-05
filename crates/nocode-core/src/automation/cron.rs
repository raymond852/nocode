//! croner 10 的行为移植：解析 cron 表达式，算「下一次触发」。
//!
//! 原版只用 croner 做解析和算时间，调度循环是自己写的，这里也一样。语法比标准五段 cron 宽：
//! 5/6/7 段、`@daily` 这类别名、`L`/`LW`/`W`/`#`/`+`、英文月份和星期，以及带冒号的
//! ISO 时间字符串（一次性）。这些写法在原版里都能存进库，所以都要算得出来。
//!
//! 与 croner 有意不同的两处：
//! - [`CronSchedule::next_after`] 保证结果严格晚于 `from`。croner 按本地字段推进再转回时间戳，
//!   在 DST 回拨的第二遍里会返回早于 `from` 的时刻（第一遍的同名时刻），那会造出重复的 runId。
//! - [`previous_fixed_calendar`] 只处理 `M H D Mo *` 这一种形状，按日历直接取候选。croner 的
//!   `previousRuns` 在不存在的日期上会抛 TypeError，这个崩溃不移植。
//! - ISO 字符串只认 `YYYY-MM-DD[T ]HH:MM[:SS[.sss]][Z|±HH:MM]`，不跟 V8 宽松的 `Date.parse`。

use chrono::{
    DateTime, Datelike, LocalResult, NaiveDate, NaiveDateTime, Offset, TimeDelta, TimeZone,
    Timelike, Utc,
};

/// JS 正则 `\s` 的字符集：比 Unicode White_Space 多 U+FEFF，少 U+0085。
pub(crate) fn is_js_whitespace(c: char) -> bool {
    c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace())
}

pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

pub(crate) fn js_split_whitespace(text: &str) -> impl Iterator<Item = &str> {
    text.split(is_js_whitespace).filter(|part| !part.is_empty())
}

/// 本地日历时间 → Unix 毫秒，语义同 JS `new Date(y, m, d, h, mi, s)`：
/// 回拨重叠取较早的一次；拨快跳过的时刻沿用切换前的 offset，所以落到切换之后。
pub(crate) fn local_to_ms<Tz: TimeZone>(tz: &Tz, naive: NaiveDateTime) -> Option<i64> {
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(at) => Some(at.timestamp_millis()),
        LocalResult::Ambiguous(first, second) => {
            // chrono 的 `Local` 把切换瞬间本身也算进重叠：回拨当天的 02:00 只出现一次，
            // 却会连带给出 02:00 PDT，而那个时刻的本地时间其实已经是 01:00 PST。
            let real =
                |at: &DateTime<Tz>| tz.from_utc_datetime(&at.naive_utc()).naive_local() == naive;
            [first, second]
                .iter()
                .filter(|at| real(at))
                .map(DateTime::timestamp_millis)
                .min()
        }
        LocalResult::None => {
            let before = naive.checked_sub_signed(TimeDelta::try_days(1)?)?;
            let offset = tz.offset_from_utc_datetime(&before).fix();
            Some(
                naive
                    .checked_sub_offset(offset)?
                    .and_utc()
                    .timestamp_millis(),
            )
        }
    }
}

/// Unix 毫秒 → 本地日历时间。
pub(crate) fn ms_to_local<Tz: TimeZone>(tz: &Tz, ms: i64) -> Option<NaiveDateTime> {
    Some(
        DateTime::<Utc>::from_timestamp_millis(ms)?
            .with_timezone(tz)
            .naive_local(),
    )
}

/// 解析好的 cron 表达式。
#[derive(Debug, Clone)]
pub struct CronSchedule {
    kind: Kind,
}

#[derive(Debug, Clone)]
enum Kind {
    /// 带时区的 ISO 字符串：绝对时刻。
    OnceAt(i64),
    /// 不带时区的 ISO 字符串：本地时间。
    OnceLocal(NaiveDateTime),
    Pattern(Box<Pattern>),
}

impl CronSchedule {
    /// 不合法返回 `None`，等价于原版 `new Cron(expr)` 抛错。
    pub fn parse(expr: &str) -> Option<Self> {
        let kind = if expr.find(':').is_some_and(|index| index > 0) {
            parse_once(expr)?
        } else {
            Kind::Pattern(Box::new(Pattern::parse(expr)?))
        };
        Some(Self { kind })
    }

    /// 严格晚于 `from_ms` 的下一次触发；没有未来触发返回 `None`。
    pub fn next_after<Tz: TimeZone>(&self, from_ms: i64, tz: &Tz) -> Option<i64> {
        match &self.kind {
            Kind::OnceAt(at) => (*at > from_ms).then_some(*at),
            Kind::OnceLocal(naive) => local_to_ms(tz, *naive).filter(|at| *at > from_ms),
            Kind::Pattern(pattern) => {
                let mut cursor = Cursor::from_naive(ms_to_local(tz, from_ms)?);
                loop {
                    cursor = pattern.advance(cursor)?;
                    let at = local_to_ms(tz, cursor.naive()?)?;
                    if at > from_ms {
                        return Some(at);
                    }
                }
            }
        }
    }
}

/// 校验 cron 表达式是否合法。
pub fn is_valid_cron_expr(expr: &str) -> bool {
    CronSchedule::parse(expr).is_some()
}

fn parse_once(expr: &str) -> Option<Kind> {
    const WITH_OFFSET: [&str; 4] = [
        "%Y-%m-%dT%H:%M:%S%.f%#z",
        "%Y-%m-%dT%H:%M%#z",
        "%Y-%m-%d %H:%M:%S%.f%#z",
        "%Y-%m-%d %H:%M%#z",
    ];
    const LOCAL: [&str; 4] = [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M",
    ];
    let text = js_trim(expr);
    // croner 取到秒，毫秒在这里丢弃。
    for format in WITH_OFFSET {
        if let Ok(at) = DateTime::parse_from_str(text, format) {
            return Some(Kind::OnceAt(at.timestamp() * 1000));
        }
    }
    for format in LOCAL {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return Some(Kind::OnceLocal(naive.with_nanosecond(0)?));
        }
    }
    None
}

/// 固定日历表达式 `M H D Mo *` 在 `from_ms` 之前最近一次命中的时刻，对应
/// `cron.previousRuns(1, new Date(from))`：起点是 `from` 向下取整到秒再减一秒。
/// 调用方只关心最近 30 分钟内的目标，所以只看今年和去年。
pub(crate) fn previous_fixed_calendar<Tz: TimeZone>(
    expr: &str,
    from_ms: i64,
    tz: &Tz,
) -> Option<i64> {
    let mut fields = js_split_whitespace(expr).map(|token| token.parse::<u32>().ok());
    let (minute, hour, day, month) = (
        fields.next()??,
        fields.next()??,
        fields.next()??,
        fields.next()??,
    );
    let limit = from_ms
        .div_euclid(1000)
        .checked_mul(1000)?
        .checked_sub(1000)?;
    let year = ms_to_local(tz, from_ms)?.year();
    [year, year.checked_sub(1)?]
        .into_iter()
        .filter_map(|year| {
            let date = NaiveDate::from_ymd_opt(year, month, day)?;
            local_to_ms(tz, date.and_hms_opt(hour, minute, 0)?)
        })
        .filter(|at| *at <= limit)
        .max()
}

const DAYS_IN_MONTH: [i64; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
const NTH_BITS: [u8; 5] = [1, 2, 4, 8, 16];
const NTH_LAST: u8 = 32;
const NTH_ANY: u8 = 63;

fn is_leap_year(year: i64) -> bool {
    year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0)
}

fn last_day_of_month(year: i64, month: i64) -> i64 {
    if month == 1 && is_leap_year(year) {
        29
    } else {
        DAYS_IN_MONTH[month as usize]
    }
}

/// 星期几，周日为 0。`day` 可以超过月末，按日历顺延（同 `Date.UTC`）。
fn weekday(year: i64, month: i64, day: i64) -> i64 {
    const MONTH_OFFSETS: [i64; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if month < 2 { year - 1 } else { year };
    (y + y.div_euclid(4) - y.div_euclid(100)
        + y.div_euclid(400)
        + MONTH_OFFSETS[month as usize]
        + day)
        .rem_euclid(7)
}

fn last_weekday(year: i64, month: i64) -> i64 {
    let last = last_day_of_month(year, month);
    match weekday(year, month, last) {
        0 => last - 2,
        6 => last - 1,
        _ => last,
    }
}

/// `day` 当天或最近的工作日，不跨月；`day` 超过月末返回 `None`。
fn nearest_weekday(year: i64, month: i64, day: i64) -> Option<i64> {
    let last = last_day_of_month(year, month);
    if day > last {
        return None;
    }
    Some(match weekday(year, month, day) {
        0 if day == last => day - 2,
        0 => day + 1,
        6 if day == 1 => day + 2,
        6 => day - 1,
        _ => day,
    })
}

fn is_nth_weekday_of_month(year: i64, month: i64, day: i64, bits: u8) -> bool {
    let target = weekday(year, month, day);
    let ordinal = (1..=day)
        .filter(|d| weekday(year, month, *d) == target)
        .count();
    if ordinal >= 1 && ordinal <= NTH_BITS.len() && bits & NTH_BITS[ordinal - 1] != 0 {
        return true;
    }
    if bits & NTH_LAST != 0 {
        let last = last_day_of_month(year, month);
        return !(day + 1..=last).any(|d| weekday(year, month, d) == target);
    }
    false
}

/// `parseInt(text, 10)`：取数字前缀，没有数字是 NaN（`None`）。超出 i64 时饱和，
/// 后面的范围校验一样会拒绝。
fn parse_int(text: &str) -> Option<i64> {
    let digits = text.bytes().take_while(u8::is_ascii_digit);
    let mut value: Option<i64> = None;
    for digit in digits {
        let previous = value.unwrap_or(0);
        value = Some(
            previous
                .saturating_mul(10)
                .saturating_add(i64::from(digit - b'0')),
        );
    }
    value
}

/// 大小写不敏感地替换全部 ASCII `needle`。
fn replace_ascii_ci(text: &str, needle: &str, replacement: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut rest = 0;
    for (index, _) in lower.match_indices(needle) {
        out.push_str(&text[rest..index]);
        out.push_str(replacement);
        rest = index + needle.len();
    }
    out.push_str(&text[rest..]);
    out
}

fn replace_alpha_months(text: &str) -> String {
    const MONTHS: [(&str, &str); 12] = [
        ("jan", "1"),
        ("feb", "2"),
        ("mar", "3"),
        ("apr", "4"),
        ("may", "5"),
        ("jun", "6"),
        ("jul", "7"),
        ("aug", "8"),
        ("sep", "9"),
        ("oct", "10"),
        ("nov", "11"),
        ("dec", "12"),
    ];
    MONTHS
        .iter()
        .fold(text.to_string(), |text, (name, number)| {
            replace_ascii_ci(&text, name, number)
        })
}

fn replace_alpha_days(text: &str) -> String {
    const DAYS: [(&str, &str); 8] = [
        ("-sun", "-7"),
        ("sun", "0"),
        ("mon", "1"),
        ("tue", "2"),
        ("wed", "3"),
        ("thu", "4"),
        ("fri", "5"),
        ("sat", "6"),
    ];
    DAYS.iter().fold(text.to_string(), |text, (name, number)| {
        replace_ascii_ci(&text, name, number)
    })
}

fn handle_nicknames(text: &str) -> Option<String> {
    let expanded = match js_trim(text).to_lowercase().as_str() {
        "@yearly" | "@annually" => "0 0 1 1 *",
        "@monthly" => "0 0 1 * *",
        "@weekly" => "0 0 * * 0",
        "@daily" | "@midnight" => "0 0 * * *",
        "@hourly" => "0 * * * *",
        "@reboot" => return None,
        _ => return Some(text.to_string()),
    };
    Some(expanded.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Second,
    Minute,
    Hour,
    Day,
    Month,
    DayOfWeek,
    Year,
    NearestWeekdays,
}

fn has_nearest_marker(text: &str) -> bool {
    text.contains(['W', 'w'])
}

/// 拆出 `#n` / 尾部 `L` 修饰，这两个只允许出现在星期段。
fn extract_nth(text: &str, field: Field) -> Option<(&str, Option<&str>)> {
    if text.contains('#') {
        if field != Field::DayOfWeek {
            return None;
        }
        let mut pieces = text.split('#');
        let body = pieces.next()?;
        return Some((body, pieces.next()));
    }
    if text.ends_with(['L', 'l']) {
        if field != Field::DayOfWeek {
            return None;
        }
        return Some((&text[..text.len() - 1], Some("L")));
    }
    Some((text, None))
}

fn validate_range(from: i64, to: i64, step: Option<i64>, length: usize) -> Option<()> {
    if from > to {
        return None;
    }
    if let Some(step) = step {
        if step == 0 || step > length as i64 {
            return None;
        }
    }
    Some(())
}

#[derive(Debug, Clone)]
struct Pattern {
    second: Vec<u8>,
    minute: Vec<u8>,
    hour: Vec<u8>,
    day: Vec<u8>,
    month: Vec<u8>,
    day_of_week: Vec<u8>,
    year: Vec<u8>,
    nearest_weekdays: Vec<u8>,
    last_day_of_month: bool,
    last_weekday: bool,
    star_dom: bool,
    star_dow: bool,
    star_year: bool,
    use_and_logic: bool,
}

impl Pattern {
    fn parse(expr: &str) -> Option<Self> {
        let mut pattern = Self {
            second: vec![0; 60],
            minute: vec![0; 60],
            hour: vec![0; 24],
            day: vec![0; 31],
            month: vec![0; 12],
            day_of_week: vec![0; 7],
            year: vec![0; 10_000],
            nearest_weekdays: vec![0; 31],
            last_day_of_month: false,
            last_weekday: false,
            star_dom: false,
            star_dow: false,
            star_year: false,
            use_and_logic: false,
        };

        let expanded = if expr.contains('@') {
            js_trim(&handle_nicknames(expr)?).to_string()
        } else {
            expr.to_string()
        };
        let mut parts: Vec<String> = js_split_whitespace(&expanded).map(str::to_string).collect();
        if !(5..=7).contains(&parts.len()) {
            return None;
        }
        if parts.len() == 5 {
            parts.insert(0, "0".to_string());
        }
        if parts.len() == 6 {
            parts.push("*".to_string());
        }

        if parts[3].eq_ignore_ascii_case("LW") {
            pattern.last_weekday = true;
            parts[3].clear();
        } else if parts[3].contains(['L', 'l']) {
            parts[3] = parts[3].replace(['L', 'l'], "");
            pattern.last_day_of_month = true;
        }
        pattern.star_dom = parts[3] == "*";
        pattern.star_year = parts[6] == "*";
        if parts[4].len() >= 3 {
            parts[4] = replace_alpha_months(&parts[4]);
        }
        if parts[5].len() >= 3 {
            parts[5] = replace_alpha_days(&parts[5]);
        }
        if let Some(rest) = parts[5].strip_prefix('+') {
            if rest.is_empty() {
                return None;
            }
            pattern.use_and_logic = true;
            parts[5] = rest.to_string();
        }
        pattern.star_dow = parts[5] == "*";
        // `?` 在通配判定之后才换成 `*`，所以 `?` 不算 star：croner 就是这样。
        if expanded.contains('?') {
            for part in &mut parts {
                *part = part.replace('?', "*");
            }
        }

        for (index, part) in parts.iter().enumerate() {
            let legal = |c: char| match c {
                '/' | '*' | ',' | '-' | '0'..='9' => true,
                'W' | 'w' | 'L' | 'l' => index == 3 || (index == 5 && matches!(c, 'L' | 'l')),
                '#' => index == 5,
                _ => false,
            };
            if !part.chars().all(legal) {
                return None;
            }
        }

        pattern.part_to_array(Field::Second, &parts[0], 0, 1)?;
        pattern.part_to_array(Field::Minute, &parts[1], 0, 1)?;
        pattern.part_to_array(Field::Hour, &parts[2], 0, 1)?;
        pattern.part_to_array(Field::Day, &parts[3], -1, 1)?;
        pattern.part_to_array(Field::Month, &parts[4], -1, 1)?;
        pattern.part_to_array(Field::DayOfWeek, &parts[5], 0, NTH_ANY)?;
        pattern.part_to_array(Field::Year, &parts[6], 0, 1)?;
        Some(pattern)
    }

    fn table_mut(&mut self, field: Field) -> &mut Vec<u8> {
        match field {
            Field::Second => &mut self.second,
            Field::Minute => &mut self.minute,
            Field::Hour => &mut self.hour,
            Field::Day => &mut self.day,
            Field::Month => &mut self.month,
            Field::DayOfWeek => &mut self.day_of_week,
            Field::Year => &mut self.year,
            Field::NearestWeekdays => &mut self.nearest_weekdays,
        }
    }

    fn part_to_array(&mut self, field: Field, text: &str, offset: i64, default: u8) -> Option<()> {
        let tolerated = field == Field::Day && (self.last_day_of_month || self.last_weekday);
        if text.is_empty() {
            return tolerated.then_some(());
        }
        if text == "*" {
            self.table_mut(field).fill(default);
            return Some(());
        }
        if text.contains(',') {
            for piece in text.split(',') {
                self.part_to_array(field, piece, offset, default)?;
            }
            return Some(());
        }
        match (text.contains('-'), text.contains('/')) {
            (true, true) => self.handle_range_with_stepping(text, field, offset, default),
            (true, false) => self.handle_range(text, field, offset, default),
            (false, true) => self.handle_stepping(text, field, default),
            (false, false) => self.handle_number(text, field, offset, default),
        }
    }

    fn handle_number(&mut self, text: &str, field: Field, offset: i64, default: u8) -> Option<()> {
        let (body, nth) = extract_nth(text, field)?;
        let nearest = has_nearest_marker(text);
        if nearest && field != Field::Day {
            return None;
        }
        let field = if nearest {
            Field::NearestWeekdays
        } else {
            field
        };
        let value = parse_int(body)?.saturating_add(offset);
        self.set_part(field, value, nth, default)
    }

    fn handle_range(&mut self, text: &str, field: Field, offset: i64, default: u8) -> Option<()> {
        if has_nearest_marker(text) {
            return None;
        }
        let (body, nth) = extract_nth(text, field)?;
        let (from, to) = body.split_once('-')?;
        if to.contains('-') {
            return None;
        }
        let from = parse_int(from)?.saturating_add(offset);
        let to = parse_int(to)?.saturating_add(offset);
        validate_range(from, to, None, 0)?;
        self.set_span(field, from, to, 1, nth, default)
    }

    fn handle_range_with_stepping(
        &mut self,
        text: &str,
        field: Field,
        offset: i64,
        default: u8,
    ) -> Option<()> {
        if has_nearest_marker(text) {
            return None;
        }
        let (body, nth) = extract_nth(text, field)?;
        let (from, rest) = body.split_once('-')?;
        let (to, step) = rest.split_once('/')?;
        let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        if !digits(from) || !digits(to) || !digits(step) {
            return None;
        }
        let from = parse_int(from)?.saturating_add(offset);
        let to = parse_int(to)?.saturating_add(offset);
        let step = parse_int(step)?;
        validate_range(from, to, Some(step), self.table_mut(field).len())?;
        self.set_span(field, from, to, step, nth, default)
    }

    fn handle_stepping(&mut self, text: &str, field: Field, default: u8) -> Option<()> {
        if has_nearest_marker(text) {
            return None;
        }
        let (body, nth) = extract_nth(text, field)?;
        let (prefix, step) = body.split_once('/')?;
        // 只认 `*/n`：数字前缀和缺前缀在 croner 里都是语法错误。
        if prefix != "*" || step.contains('/') {
            return None;
        }
        let step = parse_int(step)?;
        let length = self.table_mut(field).len();
        validate_range(0, length as i64 - 1, Some(step), length)?;
        self.set_span(field, 0, length as i64 - 1, step, nth, default)
    }

    fn set_span(
        &mut self,
        field: Field,
        from: i64,
        to: i64,
        step: i64,
        nth: Option<&str>,
        default: u8,
    ) -> Option<()> {
        let mut value = from;
        while value <= to {
            self.set_part(field, value, nth, default)?;
            value = value.saturating_add(step);
        }
        Some(())
    }

    fn set_part(&mut self, field: Field, value: i64, nth: Option<&str>, default: u8) -> Option<()> {
        let valid = match field {
            Field::DayOfWeek => {
                let value = if value == 7 { 0 } else { value };
                if !(0..=6).contains(&value) {
                    return None;
                }
                return self.set_nth_weekday(value as usize, nth);
            }
            Field::Second | Field::Minute => (0..60).contains(&value),
            Field::Hour => (0..24).contains(&value),
            Field::Day | Field::NearestWeekdays => (0..31).contains(&value),
            Field::Month => (0..12).contains(&value),
            Field::Year => (1..10_000).contains(&value),
        };
        if !valid {
            return None;
        }
        self.table_mut(field)[value as usize] = default;
        Some(())
    }

    fn set_nth_weekday(&mut self, weekday: usize, nth: Option<&str>) -> Option<()> {
        match nth.filter(|nth| !nth.is_empty()) {
            None => self.day_of_week[weekday] = NTH_ANY,
            Some(nth) if nth.eq_ignore_ascii_case("L") => {
                self.day_of_week[weekday] |= NTH_LAST;
            }
            Some(nth) => {
                if !nth.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let number = nth.parse::<usize>().ok()?;
                if !(1..=NTH_BITS.len()).contains(&number) {
                    return None;
                }
                self.day_of_week[weekday] |= NTH_BITS[number - 1];
            }
        }
        Some(())
    }

    /// 从 `cursor` 后一秒起找下一个匹配。对应 croner 的 `increment` + `recurse`，改成循环
    /// 以免在 `0 0 31 2 *` 这类永不命中的表达式上递归千年。
    fn advance(&self, mut cursor: Cursor) -> Option<Cursor> {
        const YEAR_LIMIT: i64 = 10_000;
        const STAR_YEAR_LIMIT: i64 = 3_000;
        let year_unset =
            |year: i64| (0..YEAR_LIMIT).contains(&year) && self.year[year as usize] == 0;

        cursor.second += 1;
        cursor.apply();
        let mut level = 0;
        loop {
            if level == 0 && !self.star_year {
                if year_unset(cursor.year) {
                    cursor.year = (cursor.year + 1..YEAR_LIMIT).find(|year| !year_unset(*year))?;
                    cursor.month = 0;
                    cursor.day = 1;
                    cursor.hour = 0;
                    cursor.minute = 0;
                    cursor.second = 0;
                }
                if cursor.year >= YEAR_LIMIT {
                    return None;
                }
            }

            let part = LEVELS[level];
            let found = cursor.find_next(self, part);
            if found != Found::Unchanged {
                for lower in &LEVELS[level + 1..] {
                    *cursor.part_mut(*lower) = lower.floor();
                }
                if found == Found::Nothing {
                    *cursor.parent_mut(part) += 1;
                    *cursor.part_mut(part) = part.floor();
                    cursor.apply();
                    if level == 0 && !self.star_year {
                        while year_unset(cursor.year) {
                            cursor.year += 1;
                        }
                        if cursor.year >= YEAR_LIMIT {
                            return None;
                        }
                    }
                    level = 0;
                    continue;
                }
                if cursor.apply() {
                    level = level.saturating_sub(1);
                    continue;
                }
            }

            level += 1;
            if level >= LEVELS.len() {
                return Some(cursor);
            }
            let limit = if self.star_year {
                STAR_YEAR_LIMIT
            } else {
                YEAR_LIMIT
            };
            if cursor.year >= limit {
                return None;
            }
        }
    }
}

/// croner 从高位到低位逐段对齐的顺序。
const LEVELS: [Part; 5] = [
    Part::Month,
    Part::Day,
    Part::Hour,
    Part::Minute,
    Part::Second,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Month,
    Day,
    Hour,
    Minute,
    Second,
}

impl Part {
    /// 字段值到表下标的差：只有日是 1 起算。
    fn table_offset(self) -> i64 {
        if self == Part::Day {
            -1
        } else {
            0
        }
    }

    /// 该字段的最小合法值。
    fn floor(self) -> i64 {
        -self.table_offset()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Unchanged,
    Changed,
    Nothing,
}

/// croner `CronDate` 的本地日历字段，month 从 0 起。字段可以暂时越界，`apply` 再进位。
#[derive(Debug, Clone, Copy)]
struct Cursor {
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
}

impl Cursor {
    fn from_naive(naive: NaiveDateTime) -> Self {
        Self {
            year: i64::from(naive.year()),
            month: i64::from(naive.month0()),
            day: i64::from(naive.day()),
            hour: i64::from(naive.hour()),
            minute: i64::from(naive.minute()),
            second: i64::from(naive.second()),
        }
    }

    fn naive(&self) -> Option<NaiveDateTime> {
        NaiveDate::from_ymd_opt(
            i32::try_from(self.year).ok()?,
            u32::try_from(self.month + 1).ok()?,
            u32::try_from(self.day).ok()?,
        )?
        .and_hms_opt(
            u32::try_from(self.hour).ok()?,
            u32::try_from(self.minute).ok()?,
            u32::try_from(self.second).ok()?,
        )
    }

    fn part_mut(&mut self, part: Part) -> &mut i64 {
        match part {
            Part::Month => &mut self.month,
            Part::Day => &mut self.day,
            Part::Hour => &mut self.hour,
            Part::Minute => &mut self.minute,
            Part::Second => &mut self.second,
        }
    }

    fn parent_mut(&mut self, part: Part) -> &mut i64 {
        match part {
            Part::Month => &mut self.year,
            Part::Day => &mut self.month,
            Part::Hour => &mut self.day,
            Part::Minute => &mut self.hour,
            Part::Second => &mut self.minute,
        }
    }

    /// 越界才进位，返回是否进位过。判定条件照抄 croner：小时上限是 59，
    /// 2 月按 28 天算（闰年 2/29 走一次进位，结果不变）。
    fn apply(&mut self) -> bool {
        let in_range = (0..=11).contains(&self.month)
            && self.day >= 1
            && self.day <= DAYS_IN_MONTH[self.month as usize]
            && (0..=59).contains(&self.hour)
            && (0..=59).contains(&self.minute)
            && (0..=59).contains(&self.second);
        if in_range {
            return false;
        }
        self.normalize();
        true
    }

    /// `Date.UTC` 的日历进位。
    fn normalize(&mut self) {
        let minutes = self.minute + self.second.div_euclid(60);
        self.second = self.second.rem_euclid(60);
        let hours = self.hour + minutes.div_euclid(60);
        self.minute = minutes.rem_euclid(60);
        self.day += hours.div_euclid(24);
        self.hour = hours.rem_euclid(24);
        self.year += self.month.div_euclid(12);
        self.month = self.month.rem_euclid(12);
        while self.day < 1 {
            if self.month == 0 {
                self.month = 11;
                self.year -= 1;
            } else {
                self.month -= 1;
            }
            self.day += last_day_of_month(self.year, self.month);
        }
        loop {
            let last = last_day_of_month(self.year, self.month);
            if self.day <= last {
                break;
            }
            self.day -= last;
            if self.month == 11 {
                self.month = 0;
                self.year += 1;
            } else {
                self.month += 1;
            }
        }
    }

    fn find_next(&mut self, pattern: &Pattern, part: Part) -> Found {
        let offset = part.table_offset();
        let table = match part {
            Part::Month => &pattern.month,
            Part::Day => &pattern.day,
            Part::Hour => &pattern.hour,
            Part::Minute => &pattern.minute,
            Part::Second => &pattern.second,
        };
        let previous = *self.part_mut(part);
        let is_day = part == Part::Day;
        for index in (previous + offset)..table.len() as i64 {
            let mut matched = usize::try_from(index)
                .ok()
                .and_then(|index| table.get(index))
                .is_some_and(|value| *value != 0);
            if is_day {
                matched = self.day_matches(pattern, index, matched);
            }
            if matched {
                let value = index - offset;
                *self.part_mut(part) = value;
                return if value == previous {
                    Found::Unchanged
                } else {
                    Found::Changed
                };
            }
        }
        Found::Nothing
    }

    /// 日这一段除了表以外还要看 `W`、`LW`、`L` 和星期段。`index` 是 0 起算的日下标。
    fn day_matches(&self, pattern: &Pattern, index: i64, mut matched: bool) -> bool {
        let (year, month) = (self.year, self.month);
        let day = index + 1;
        if !matched {
            matched = pattern
                .nearest_weekdays
                .iter()
                .enumerate()
                .filter(|(_, flag)| **flag != 0)
                .any(|(slot, _)| nearest_weekday(year, month, slot as i64 + 1) == Some(day));
        }
        if pattern.last_weekday && day == last_weekday(year, month) {
            matched = true;
        }
        if pattern.last_day_of_month && day == last_day_of_month(year, month) {
            matched = true;
        }
        if pattern.star_dow {
            return matched;
        }
        let bits = pattern.day_of_week[(weekday(year, month, 1) + index).rem_euclid(7) as usize];
        let weekday_matched = bits != 0 && is_nth_weekday_of_month(year, month, day, bits);
        if pattern.use_and_logic {
            matched && weekday_matched
        } else if !pattern.star_dom {
            matched || weekday_matched
        } else {
            matched && weekday_matched
        }
    }
}

#[cfg(test)]
pub(crate) mod test_zone {
    use chrono::{FixedOffset, LocalResult, NaiveDate, NaiveDateTime, TimeZone};

    /// 测试用时区：`(生效的 UTC 秒, 该段 offset 秒)` 升序排列。第一段的生效时间取极小值。
    /// `inclusive_end` 让每段把结束瞬间也算进去。
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct TestZone {
        pub segments: &'static [(i64, i32)],
        pub inclusive_end: bool,
    }

    /// 2026 年美国太平洋时间：3/8 02:00 拨快，11/1 02:00 回拨。
    pub(crate) const PACIFIC: TestZone = TestZone {
        segments: &[
            (i64::MIN, -8 * 3600),
            (1_772_964_000, -7 * 3600),
            (1_793_523_600, -8 * 3600),
        ],
        inclusive_end: false,
    };

    /// 零点切换的时区：2026/3/8 00:00 拨快到 01:00，11/1 01:00 回拨到 00:00。
    pub(crate) const MIDNIGHT_SHIFT: TestZone = TestZone {
        segments: &[
            (i64::MIN, -5 * 3600),
            (1_772_946_000, -4 * 3600),
            (1_793_509_200, -5 * 3600),
        ],
        inclusive_end: false,
    };

    impl TestZone {
        fn offset_at(&self, utc_seconds: i64) -> i32 {
            self.segments
                .iter()
                .rev()
                .find(|(start, _)| *start <= utc_seconds)
                .map_or(0, |(_, offset)| *offset)
        }
    }

    fn fixed(seconds: i32) -> FixedOffset {
        FixedOffset::east_opt(seconds).unwrap()
    }

    impl TimeZone for TestZone {
        type Offset = FixedOffset;

        fn from_offset(_offset: &FixedOffset) -> Self {
            PACIFIC
        }

        fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<FixedOffset> {
            self.offset_from_local_datetime(&local.and_hms_opt(0, 0, 0).unwrap())
        }

        fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<FixedOffset> {
            let wall = local.and_utc().timestamp();
            let mut hits = Vec::new();
            for (index, (start, offset)) in self.segments.iter().enumerate() {
                let utc = wall - i64::from(*offset);
                let end = self.segments.get(index + 1).map_or(i64::MAX, |next| next.0);
                if *start <= utc && (utc < end || (self.inclusive_end && utc == end)) {
                    hits.push(*offset);
                }
            }
            match hits.as_slice() {
                [] => LocalResult::None,
                [one] => LocalResult::Single(fixed(*one)),
                [first, second, ..] => LocalResult::Ambiguous(fixed(*first), fixed(*second)),
            }
        }

        fn offset_from_utc_date(&self, utc: &NaiveDate) -> FixedOffset {
            self.offset_from_utc_datetime(&utc.and_hms_opt(0, 0, 0).unwrap())
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            fixed(self.offset_at(utc.and_utc().timestamp()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_zone::{TestZone, MIDNIGHT_SHIFT, PACIFIC};
    use super::*;
    use chrono::FixedOffset;

    /// 复现 chrono `Local` 的边界行为：切换瞬间的本地时刻也判成重叠。
    const BOUNDARY_AMBIGUOUS: TestZone = TestZone {
        inclusive_end: true,
        ..PACIFIC
    };

    fn utc() -> FixedOffset {
        FixedOffset::east_opt(0).unwrap()
    }

    fn ms(text: &str) -> i64 {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .timestamp_millis()
    }

    fn iso(at: i64) -> String {
        DateTime::<Utc>::from_timestamp_millis(at)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }

    fn next(expr: &str, from: &str) -> Option<String> {
        CronSchedule::parse(expr)
            .unwrap_or_else(|| panic!("should parse: {expr}"))
            .next_after(ms(from), &utc())
            .map(iso)
    }

    fn next_in<Tz: TimeZone>(expr: &str, from: &str, tz: &Tz) -> Option<String> {
        CronSchedule::parse(expr)
            .unwrap()
            .next_after(ms(from), tz)
            .map(iso)
    }

    #[test]
    fn rejects_what_croner_rejects() {
        for bad in [
            "",
            "   ",
            "* * * *",
            "* * * * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 0 *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "*/61 * * * *",
            "5/10 * * * *",
            "/5 * * * *",
            "10-5 * * * *",
            "1-2-3 * * * *",
            "1-5/0 * * * *",
            "1-5/61 * * * *",
            "abc * * * *",
            "* * * * +",
            "* * * * 1#6",
            "* * * * 1#0",
            "* * * * 1#x",
            "1#2 * * * *",
            "* * 15W-20 * *",
            "* 15W * * *",
            "@reboot",
            "@unknown",
            "* * * * * * 0",
            "* * * * * * 10000",
            "* * * * * * */2",
            "99999999999999999999 * * * *",
            "2026-13-45T10:00:00",
            "not:a:date",
        ] {
            assert!(!is_valid_cron_expr(bad), "should reject {bad:?}");
        }
    }

    #[test]
    fn accepts_the_extended_syntax_croner_accepts() {
        for good in [
            "* * * * *",
            "0 9 * * 1-5",
            "*/20 * * * *",
            "1-30/5 * * * *",
            "0 9 * jan-mar mon",
            "0 9 * * sun",
            "0 9 * * 7",
            "0 9 * * fri-sun",
            "0 0 L * *",
            "0 0 LW * *",
            "0 0 15W * *",
            "0 0 * * 1#2",
            "0 0 * * 5L",
            "0 0 * * +1",
            "0 0 1 * +1",
            "? ? ? ? ?",
            "@daily",
            " @HOURLY ",
            "30 * * * * *",
            "0 0 0 1 1 * 2030",
            "2026-03-05T10:00:00",
            "2026-03-05 10:00",
            "2026-03-05T10:00:00Z",
            "2026-03-05T10:00:00.250+08:00",
            "2026-03-05T10:00+08:00",
            "\u{feff}0 9 * * *\u{feff}",
        ] {
            assert!(is_valid_cron_expr(good), "should accept {good:?}");
        }
    }

    #[test]
    fn next_is_strictly_later_than_from() {
        assert_eq!(
            next("* * * * *", "2026-05-01T10:00:00Z").as_deref(),
            Some("2026-05-01T10:01:00Z")
        );
        assert_eq!(
            next("* * * * *", "2026-05-01T10:00:59.900Z").as_deref(),
            Some("2026-05-01T10:01:00Z")
        );
        assert_eq!(
            next("0 9 * * *", "2026-05-01T09:00:00Z").as_deref(),
            Some("2026-05-02T09:00:00Z")
        );
    }

    #[test]
    fn month_end_and_leap_day() {
        assert_eq!(
            next("0 12 31 * *", "2026-04-01T00:00:00Z").as_deref(),
            Some("2026-05-31T12:00:00Z")
        );
        assert_eq!(
            next("0 0 L * *", "2026-02-01T00:00:00Z").as_deref(),
            Some("2026-02-28T00:00:00Z")
        );
        assert_eq!(
            next("0 0 L * *", "2028-02-01T00:00:00Z").as_deref(),
            Some("2028-02-29T00:00:00Z")
        );
        assert_eq!(
            next("0 9 29 2 *", "2026-01-01T00:00:00Z").as_deref(),
            Some("2028-02-29T09:00:00Z")
        );
        assert_eq!(
            next("* * * * *", "2026-12-31T23:59:00Z").as_deref(),
            Some("2027-01-01T00:00:00Z")
        );
    }

    #[test]
    fn impossible_dates_are_valid_but_never_fire() {
        assert_eq!(next("0 9 31 4 *", "2026-01-01T00:00:00Z"), None);
        assert_eq!(next("0 9 30 2 *", "2026-01-01T00:00:00Z"), None);
        assert_eq!(
            next("0 0 1 * +1#5", "2026-01-01T00:00:00Z").as_deref(),
            None
        );
    }

    #[test]
    fn dom_and_dow_are_ored_unless_plus_is_used() {
        // 2026-05-01 周五由 DOM 命中，接下来的 5/4 周一由 DOW 命中。
        assert_eq!(
            next("0 0 1 * 1", "2026-04-30T00:00:00Z").as_deref(),
            Some("2026-05-01T00:00:00Z")
        );
        assert_eq!(
            next("0 0 1 * 1", "2026-05-01T00:00:00Z").as_deref(),
            Some("2026-05-04T00:00:00Z")
        );
        // croner 的日循环不看月末：2/30 按星期段命中后进位成 3/2，3/1 就被跳过了。
        // 这是原版线上的行为（用真 croner 核对过），照搬。
        assert_eq!(
            next("0 0 1 * 1", "2026-02-28T00:00:00Z").as_deref(),
            Some("2026-03-02T00:00:00Z")
        );
        // `+` 要求两者同时成立：下一个周一恰逢 1 号是 2026-06-01。
        assert_eq!(
            next("0 0 1 * +1", "2026-03-01T00:00:00Z").as_deref(),
            Some("2026-06-01T00:00:00Z")
        );
    }

    #[test]
    fn question_mark_is_not_a_wildcard_for_the_or_rule() {
        // croner 先判 star 再替换 `?`：DOM 写 `?` 时星期段形同虚设，每天都命中。
        assert_eq!(
            next("0 9 ? * 1", "2026-05-02T00:00:00Z").as_deref(),
            Some("2026-05-02T09:00:00Z")
        );
    }

    #[test]
    fn nth_and_last_weekday_modifiers() {
        // 2026 年 5 月：第二个周一是 11 号，最后一个周五是 29 号。
        assert_eq!(
            next("0 0 * * 1#2", "2026-05-01T00:00:00Z").as_deref(),
            Some("2026-05-11T00:00:00Z")
        );
        assert_eq!(
            next("0 0 * * 5L", "2026-05-01T00:00:00Z").as_deref(),
            Some("2026-05-29T00:00:00Z")
        );
    }

    #[test]
    fn nearest_and_last_workday_modifiers() {
        // 2026-08-01 是周六：1W 不跨月，落到 3 号周一；2026-05-31 是周日：LW 是 29 号。
        assert_eq!(
            next("0 0 1W * *", "2026-07-31T00:00:00Z").as_deref(),
            Some("2026-08-03T00:00:00Z")
        );
        assert_eq!(
            next("0 0 LW * *", "2026-05-01T00:00:00Z").as_deref(),
            Some("2026-05-29T00:00:00Z")
        );
    }

    #[test]
    fn explicit_year_bounds_the_search() {
        assert_eq!(
            next("0 0 0 1 1 * 2030", "2026-05-01T00:00:00Z").as_deref(),
            Some("2030-01-01T00:00:00Z")
        );
        assert_eq!(next("0 0 0 1 1 * 2020", "2026-05-01T00:00:00Z"), None);
    }

    #[test]
    fn once_strings_fire_once() {
        assert_eq!(
            next("2026-05-01T10:00:00Z", "2026-05-01T09:00:00Z").as_deref(),
            Some("2026-05-01T10:00:00Z")
        );
        assert_eq!(next("2026-05-01T10:00:00Z", "2026-05-01T10:00:00Z"), None);
        assert_eq!(
            next_in("2026-05-01T10:00:00", "2026-05-01T00:00:00Z", &PACIFIC).as_deref(),
            Some("2026-05-01T17:00:00Z")
        );
    }

    #[test]
    fn spring_forward_gap_moves_later_like_js_date() {
        // 3/8 02:30 不存在，JS 用切换前的 offset（-8）换算，落到 03:30 PDT = 10:30Z。
        assert_eq!(
            next_in("30 2 * * *", "2026-03-08T09:00:00Z", &PACIFIC).as_deref(),
            Some("2026-03-08T10:30:00Z")
        );
        // 第二天恢复正常的 02:30 PDT。
        assert_eq!(
            next_in("30 2 * * *", "2026-03-08T10:30:00Z", &PACIFIC).as_deref(),
            Some("2026-03-09T09:30:00Z")
        );
    }

    #[test]
    fn fall_back_overlap_uses_the_first_occurrence_and_never_goes_backwards() {
        // 第一遍 01:30 PDT = 08:30Z。
        assert_eq!(
            next_in("30 1 * * *", "2026-11-01T07:00:00Z", &PACIFIC).as_deref(),
            Some("2026-11-01T08:30:00Z")
        );
        // 第一遍触发之后不再触发第二遍。
        assert_eq!(
            next_in("30 1 * * *", "2026-11-01T08:30:00Z", &PACIFIC).as_deref(),
            Some("2026-11-02T09:30:00Z")
        );
        // from 在第二遍里（01:10 PST = 09:10Z）：01:30 的本地字段换算回第一遍，
        // 比 from 早，croner 会把它返回；这里必须继续往后找。
        assert_eq!(
            next_in("30 * * * *", "2026-11-01T09:10:00Z", &PACIFIC).as_deref(),
            Some("2026-11-01T10:30:00Z")
        );
    }

    #[test]
    fn exact_transition_instants_are_not_part_of_the_overlap() {
        // 回拨当天本地 02:00 只出现一次（PST，10:00Z）。
        assert_eq!(
            next_in("0 2 * * *", "2026-11-01T09:30:00Z", &PACIFIC).as_deref(),
            Some("2026-11-01T10:00:00Z")
        );
        assert_eq!(
            next_in("0 2 * * *", "2026-11-01T09:30:00Z", &BOUNDARY_AMBIGUOUS).as_deref(),
            Some("2026-11-01T10:00:00Z")
        );
    }

    #[test]
    fn midnight_transitions() {
        // 3/8 00:00 不存在：00:30 落到切换后的 01:30 EDT = 05:30Z。
        assert_eq!(
            next_in("30 0 * * *", "2026-03-08T00:00:00Z", &MIDNIGHT_SHIFT).as_deref(),
            Some("2026-03-08T05:30:00Z")
        );
        // 11/1 00:30 出现两次，取第一次（EDT，04:30Z）。
        assert_eq!(
            next_in("30 0 * * *", "2026-11-01T00:00:00Z", &MIDNIGHT_SHIFT).as_deref(),
            Some("2026-11-01T04:30:00Z")
        );
    }

    #[test]
    fn previous_fixed_calendar_finds_the_last_matching_instant() {
        let from = ms("2026-05-01T10:05:00Z");
        assert_eq!(
            previous_fixed_calendar("0 10 1 5 *", from, &utc())
                .map(iso)
                .as_deref(),
            Some("2026-05-01T10:00:00Z")
        );
        // 今年的还没到，退到去年。
        assert_eq!(
            previous_fixed_calendar("0 11 1 5 *", from, &utc())
                .map(iso)
                .as_deref(),
            Some("2025-05-01T11:00:00Z")
        );
        // 目标就在当前这一秒里时不算「之前」，与 croner 的 second-1 起点一致。
        assert_eq!(
            previous_fixed_calendar("0 10 1 5 *", ms("2026-05-01T10:00:00.500Z"), &utc())
                .map(iso)
                .as_deref(),
            Some("2025-05-01T10:00:00Z")
        );
        // 不存在的日期不崩溃。
        assert_eq!(previous_fixed_calendar("0 9 31 4 *", from, &utc()), None);
        assert_eq!(previous_fixed_calendar("0 9 29 2 *", from, &utc()), None);
    }

    #[test]
    fn hostile_input_neither_panics_nor_hangs() {
        for expr in [
            "0 0 0 31 2 * *",
            "59 59 23 31 12 * 9999",
            "0 0 1 1 * * 9999",
            "1-99999999999999999999/1 * * * *",
            "* * * * 1,2,3,4,5,6,7,0",
            "\u{202e}* * * * *",
            "日 * * * *",
            "L L L L L",
            "- - - - -",
            ", , , , ,",
            "#### * * * *",
        ] {
            if let Some(schedule) = CronSchedule::parse(expr) {
                let _ = schedule.next_after(ms("2026-05-01T00:00:00Z"), &utc());
            }
        }
        let schedule = CronSchedule::parse("* * * * *").unwrap();
        assert_eq!(schedule.next_after(i64::MAX, &utc()), None);
        assert_eq!(schedule.next_after(i64::MIN, &utc()), None);
    }
}

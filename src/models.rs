#[derive(Debug, Clone, PartialEq)]
pub enum TaskStatus {
    Pending,
    InProgress,
    Done,
}

impl TaskStatus {
    pub fn from_str(s: &str) -> Self {
        match s {
            "InProgress" => Self::InProgress,
            "Done" => Self::Done,
            _ => Self::Pending,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::InProgress => "InProgress",
            Self::Done => "Done",
        }
    }

    pub fn emoji(&self) -> &'static str {
        match self {
            Self::Pending => "⏳",
            Self::InProgress => "🔄",
            Self::Done => "✅",
        }
    }

    pub fn display(&self) -> &'static str {
        match self {
            Self::Pending => "待機中",
            Self::InProgress => "進行中",
            Self::Done => "完了",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Priority {
    Low,
    Medium,
    High,
}

impl Priority {
    pub fn from_str(s: &str) -> Self {
        match s {
            "Low" => Self::Low,
            "High" => Self::High,
            _ => Self::Medium,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
        }
    }

    pub fn emoji(&self) -> &'static str {
        match self {
            Self::Low => "🟢",
            Self::Medium => "🟡",
            Self::High => "🔴",
        }
    }

    pub fn display(&self) -> &'static str {
        match self {
            Self::Low => "低",
            Self::Medium => "中",
            Self::High => "高",
        }
    }
}

/// タスク一覧の並び順
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum TaskSort {
    #[default]
    Priority,
    DueDate,
    Created,
}

/// タスク一覧・検索の条件
#[derive(Debug, Clone, Default)]
pub struct TaskQuery {
    pub status: Option<TaskStatus>,
    pub assignee: Option<String>,
    pub keyword: Option<String>,
    pub sort: TaskSort,
}

/// (remind_before_secs, reminded)
pub type ReminderEntry = (i64, bool);

#[derive(Debug, Clone)]
pub struct Task {
    pub id: i64,
    pub user_id: String,
    pub guild_id: String,
    pub title: String,
    pub description: Option<String>,
    pub status: TaskStatus,
    pub priority: Priority,
    pub due_date: Option<String>,
    pub created_at: String,
    pub channel_id: Option<String>,
    /// (remind_before_secs, reminded) のリスト（秒数昇順）
    pub reminders: Vec<ReminderEntry>,
    /// Discord スケジュールイベント ID
    pub discord_event_id: Option<String>,
    /// 担当者のユーザー ID
    pub assignees: Vec<String>,
}

impl Task {
    /// 通知でメンションする相手（担当者がいれば担当者、いなければ作成者）
    pub fn notify_targets(&self) -> Vec<String> {
        if self.assignees.is_empty() {
            vec![self.user_id.clone()]
        } else {
            self.assignees.clone()
        }
    }
}

/// バックグラウンドチェッカーが処理する未送信リマインダー
#[derive(Debug, Clone)]
pub struct PendingReminder {
    pub reminder_id: i64,
    pub task: Task,
    pub remind_before: i64,
}

/// ユーザー ID のリストをメンション文字列にする
pub fn mentions(user_ids: &[String]) -> String {
    user_ids
        .iter()
        .map(|id| format!("<@{id}>"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 宿題の種類
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwKind {
    /// 宿題（人ごとに完了を記録する）
    Homework,
    /// テスト・小テスト（完了の概念はない）
    Exam,
}

impl HwKind {
    pub fn from_str(s: &str) -> Self {
        match s {
            "exam" => Self::Exam,
            _ => Self::Homework,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Homework => "homework",
            Self::Exam => "exam",
        }
    }

    pub fn emoji(&self) -> &'static str {
        match self {
            Self::Homework => "📘",
            Self::Exam => "📝",
        }
    }

    pub fn display(&self) -> &'static str {
        match self {
            Self::Homework => "宿題",
            Self::Exam => "テスト",
        }
    }
}

/// 宿題・テスト（課題はサーバーで共有し、完了状態は人ごとに持つ）
#[derive(Debug, Clone)]
pub struct Homework {
    pub id: i64,
    pub kind: HwKind,
    pub guild_id: String,
    pub channel_id: String,
    pub created_by: String,
    pub subject: String,
    pub title: String,
    pub description: Option<String>,
    /// 正規化済みの期限（設定タイムゾーンの時刻）
    pub due_date: String,
    /// 登録日時（UNIX 秒）
    pub created_at: i64,
    /// 完了したユーザー ID
    pub done_by: Vec<String>,
    /// 毎週の宿題から自動登録された場合、その設定 ID
    pub repeat_id: Option<i64>,
}

/// 自分だけの宿題・テストを入れる「自分だけのスペース」の ID。
/// サーバー ID の代わりに guild_id に入れる。サーバー ID は数字だけなので、先頭の `u` で見分けられる
pub fn personal_space(user_id: &str) -> String {
    format!("u{user_id}")
}

/// 自分だけのスペースなら、その持ち主のユーザー ID
pub fn personal_owner(space: &str) -> Option<&str> {
    space
        .strip_prefix('u')
        .filter(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// 自分だけのスペースの表示名
pub const PERSONAL_NAME: &str = "自分だけ";

impl Homework {
    pub fn is_done_by(&self, user_id: &str) -> bool {
        self.done_by.iter().any(|u| u == user_id)
    }

    /// 自分だけの宿題・テストなら、その持ち主のユーザー ID
    pub fn owner(&self) -> Option<&str> {
        personal_owner(&self.guild_id)
    }

    /// 一覧などで使う「科目｜タイトル」形式の表示名（テストは 📝 付き）
    pub fn label(&self) -> String {
        match self.kind {
            HwKind::Homework => format!("{}｜{}", self.subject, self.title),
            HwKind::Exam => format!("📝 {}｜{}", self.subject, self.title),
        }
    }
}

/// 新しく登録する宿題・テスト
#[derive(Debug, Clone)]
pub struct NewHomework {
    pub kind: HwKind,
    pub guild_id: String,
    pub channel_id: String,
    pub created_by: String,
    pub subject: String,
    pub title: String,
    pub description: Option<String>,
    /// 正規化済みの期限
    pub due_date: String,
    pub repeat_id: Option<i64>,
}

/// 毎週の宿題の設定
#[derive(Debug, Clone, PartialEq)]
pub struct HwRepeat {
    pub id: i64,
    pub guild_id: String,
    pub channel_id: String,
    pub created_by: String,
    pub subject: String,
    pub title: String,
    pub description: Option<String>,
    /// 曜日（0 = 月曜 〜 6 = 日曜）
    pub weekday: u32,
    /// 期限の時刻 `HH:MM`
    pub time: String,
    /// 最後に自動登録した宿題の期限
    pub last_due: Option<String>,
}

pub const WEEKDAYS_JA: [&str; 7] = ["月", "火", "水", "木", "金", "土", "日"];

/// 宿題一覧の条件
#[derive(Debug, Clone, Default)]
pub struct HwQuery {
    /// 種類（None ならすべて）
    pub kind: Option<HwKind>,
    pub subject: Option<String>,
    /// 科目・内容・メモに含まれるキーワード
    pub keyword: Option<String>,
    /// この期限以降（正規化フォーマット、含む）
    pub due_from: Option<String>,
    /// この期限より前（正規化フォーマット、含まない）
    pub due_until: Option<String>,
    /// このユーザーが未完了のものだけ
    pub not_done_by: Option<String>,
    /// このユーザーが完了済みのものだけ
    pub done_by: Option<String>,
    /// 期限の新しい順にする
    pub newest_first: bool,
}

/// サーバーごとの宿題設定
#[derive(Debug, Clone, PartialEq)]
pub struct HwSettings {
    pub guild_id: String,
    /// 通知・まとめ投稿のチャンネル（未設定なら宿題を登録したチャンネル）
    pub channel_id: Option<String>,
    /// チャンネルへの事前通知（期限の何秒前か、None でオフ）
    pub remind_before: Option<i64>,
    /// 毎日のまとめ投稿の時刻 `HH:MM`（None でオフ、初期値は DEFAULT_SUMMARY_TIME）
    pub summary_time: Option<String>,
    /// 日付だけ指定されたときの期限の時刻 `HH:MM`
    pub default_time: String,
    /// 最後にまとめ投稿した日 `YYYY-MM-DD`
    pub last_summary_date: Option<String>,
    /// 課題の通知でメンションするロール
    pub notify_role_id: Option<String>,
    /// 通知などの本文に入った URL のカード（埋め込み）を出さない（初期値: オン）
    pub hide_link_previews: bool,
    /// 通知ロールを登録時・期限前の通知でもメンションする（初期値: オフ = まとめ投稿だけ）
    pub mention_all: bool,
}

impl HwSettings {
    pub const DEFAULT_REMIND_BEFORE: i64 = 24 * 3600;
    pub const DEFAULT_TIME: &'static str = "08:30";
    pub const DEFAULT_SUMMARY_TIME: &'static str = "21:00";
    /// 期限前の通知・DM 通知で選べるタイミング（秒）
    pub const REMIND_CHOICES: [i64; 6] = [
        3600,
        3 * 3600,
        6 * 3600,
        24 * 3600,
        2 * 24 * 3600,
        7 * 24 * 3600,
    ];

    pub fn default_for(guild_id: String) -> Self {
        Self {
            guild_id,
            channel_id: None,
            remind_before: Some(Self::DEFAULT_REMIND_BEFORE),
            summary_time: Some(Self::DEFAULT_SUMMARY_TIME.to_string()),
            default_time: Self::DEFAULT_TIME.to_string(),
            last_summary_date: None,
            notify_role_id: None,
            hide_link_previews: true,
            mention_all: false,
        }
    }

    /// 通知ロールのメンション（メッセージ本文の先頭に付ける）
    pub fn role_mention(&self) -> Option<String> {
        self.notify_role_id.as_ref().map(|r| format!("<@&{r}>"))
    }

    /// 登録時・期限前の通知でメンションするときだけ自分を返す（まとめ投稿だけの設定なら None）。
    /// `with_role_mention`・`role_allowed_mentions` に渡す
    pub fn for_event_mention(&self) -> Option<&Self> {
        self.mention_all.then_some(self)
    }
}

/// 個人の設定（DM で届く通知とまとめ）
#[derive(Debug, Clone, PartialEq)]
pub struct UserSettings {
    pub user_id: String,
    /// 自分だけの宿題・テストを DM で知らせるタイミング（期限の何秒前か、None でオフ。初期値 1日前）
    pub remind_before: Option<i64>,
    /// 毎日のまとめを DM で受け取る時刻 `HH:MM`（None でオフ。初期値オフ）
    pub summary_time: Option<String>,
    /// DM を送らない曜日（ビット。月曜 = 1 << 0 … 日曜 = 1 << 6）
    pub quiet_days: u8,
    /// 最後にまとめを送った日 `YYYY-MM-DD`
    pub last_summary_date: Option<String>,
}

impl UserSettings {
    pub const DEFAULT_REMIND_BEFORE: i64 = 24 * 3600;

    pub fn default_for(user_id: String) -> Self {
        Self {
            user_id,
            remind_before: Some(Self::DEFAULT_REMIND_BEFORE),
            summary_time: None,
            quiet_days: 0,
            last_summary_date: None,
        }
    }

    /// その曜日（0 = 月曜）は DM を送らない日か
    pub fn is_quiet(&self, weekday_from_monday: u32) -> bool {
        weekday_from_monday < 7 && self.quiet_days & (1 << weekday_from_monday) != 0
    }
}

/// 個人の設定で変更する項目（None は変更しない）
#[derive(Debug, Default)]
pub struct UserSettingsPatch {
    pub remind_before: Option<Option<i64>>,
    pub summary_time: Option<Option<String>>,
    pub quiet_days: Option<u8>,
}

/// 「土日」「月,水」「平日」などを曜日のビットにする（なし・オフは 0）。解釈できなければ None
pub fn parse_quiet_days(input: &str) -> Option<u8> {
    let s = input.trim();
    if matches!(s, "" | "なし" | "オフ" | "off" | "OFF" | "none") {
        return Some(0);
    }
    let mut bits = 0u8;
    let mut rest = s;
    while !rest.is_empty() {
        // 「平日」「週末」はまとめて、「曜日」「曜」は読み飛ばす（「土曜日」の「日」を日曜と読まない）
        if let Some(r) = rest.strip_prefix("平日") {
            bits |= 0b001_1111;
            rest = r;
            continue;
        }
        if let Some(r) = rest.strip_prefix("週末") {
            bits |= 0b110_0000;
            rest = r;
            continue;
        }
        if let Some(r) = rest
            .strip_prefix("曜日")
            .or_else(|| rest.strip_prefix('曜'))
        {
            rest = r;
            continue;
        }
        let c = rest.chars().next()?;
        match WEEKDAYS_JA.iter().position(|w| w.starts_with(c)) {
            Some(i) => bits |= 1 << i,
            None if matches!(c, ',' | '、' | '・' | ' ' | '　' | '/' | 'と') => {}
            None => return None,
        }
        rest = &rest[c.len_utf8()..];
    }
    Some(bits)
}

/// 曜日のビットを「土・日」のような表示にする（0 は「なし」）
pub fn format_quiet_days(bits: u8) -> String {
    if bits & 0x7f == 0 {
        return "なし".to_string();
    }
    WEEKDAYS_JA
        .iter()
        .enumerate()
        .filter(|(i, _)| bits & (1 << i) != 0)
        .map(|(_, w)| *w)
        .collect::<Vec<_>>()
        .join("・")
}

/// `/hw settings` で変更する項目（None は変更しない）
#[derive(Debug, Default)]
pub struct HwSettingsPatch {
    /// Some(None) で通知チャンネルを未設定に戻す
    pub channel_id: Option<Option<String>>,
    pub remind_before: Option<Option<i64>>,
    pub summary_time: Option<Option<String>>,
    pub default_time: Option<String>,
    /// Some(None) で通知ロールを解除
    pub notify_role_id: Option<Option<String>>,
    pub hide_link_previews: Option<bool>,
    pub mention_all: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_spaces_are_told_apart_from_servers() {
        assert_eq!(personal_space("123"), "u123");
        assert_eq!(personal_owner("u123"), Some("123"));
        // サーバー ID（数字だけ）や、形の違うものは自分だけのスペースではない
        assert_eq!(personal_owner("123"), None);
        assert_eq!(personal_owner("u"), None);
        assert_eq!(personal_owner("u12a"), None);
        assert_eq!(personal_owner("uu1"), None);
    }

    #[test]
    fn parses_quiet_days() {
        let sat_sun = (1 << 5) | (1 << 6);
        assert_eq!(parse_quiet_days("土日"), Some(sat_sun));
        assert_eq!(parse_quiet_days("土曜日と日曜日"), Some(sat_sun));
        assert_eq!(parse_quiet_days("土曜日"), Some(1 << 5));
        assert_eq!(parse_quiet_days("週末"), Some(sat_sun));
        assert_eq!(parse_quiet_days("月、水・金"), Some(0b001_0101));
        assert_eq!(parse_quiet_days("平日"), Some(0b001_1111));
        assert_eq!(parse_quiet_days("なし"), Some(0));
        assert_eq!(parse_quiet_days("毎週"), None);
        assert_eq!(format_quiet_days(sat_sun), "土・日");
        assert_eq!(format_quiet_days(0), "なし");

        let mut s = UserSettings::default_for("1".into());
        s.quiet_days = sat_sun;
        assert!(s.is_quiet(5) && s.is_quiet(6) && !s.is_quiet(0));
    }
}

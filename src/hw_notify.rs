use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, Timelike, Utc};
use poise::serenity_prelude::{
    self as serenity, ChannelId, Colour, CreateAllowedMentions, CreateEmbed, CreateEmbedFooter,
    CreateMessage, Http, HttpError, MessageFlags, RoleId, UserId,
};

use crate::{
    Error,
    commands::{WebTab, done_buttons, web_button},
    db::Database,
    members::Members,
    mine::{self, MineItem},
    models::{Homework, HwKind, HwQuery, HwSettings, Task, UserSettings, WEEKDAYS_JA, mentions},
    time::{DUE_FORMAT, due_to_utc, local_now, local_to_utc, next_weekly, parse_time, timezone},
};

/// 事前通知の最大（1週間）＋余裕
const LOOKAHEAD_DAYS: i64 = 8;
/// まとめ投稿の時刻を過ぎてからこの時間内なら投稿する（ボット再起動直後の取りこぼし対策）
const SUMMARY_GRACE_MINUTES: i64 = 30;
/// まとめ投稿に載せる宿題の期間（日）
const SUMMARY_DAYS: i64 = 7;
/// まとめ投稿に載せるテストの期間（日）
const SUMMARY_EXAM_DAYS: i64 = 14;

/// 送信済みの記録で、チャンネルへの通知を表す宛先（DM はユーザー ID）
const CHANNEL_TARGET: &str = "channel";

/// 期限前の通知は、夜 QUIET_START 時より遅く・朝 QUIET_END 時より早くは送らない
const QUIET_START: u32 = 22;
const QUIET_END: u32 = 7;

/// 期限前の通知を送る時刻（期限の remind_before 秒前を、夜中に当たるときだけずらす）
///
/// - 22:00〜24:00 に当たるときは、その晩の 22:00 に早める
///   （例: 23:59 締め切りの「1日前」は前日の 23:59 ではなく前日の 22:00）
/// - 0:00〜7:00 に当たるときは朝 7:00 にずらす。それだと期限に間に合わないときは前の晩の 22:00
pub fn notify_time(due: DateTime<Utc>, remind_before: i64) -> DateTime<Utc> {
    let at = due - Duration::seconds(remind_before);
    let tz = timezone();
    let local = at.with_timezone(&tz).naive_local();
    let hour = local.hour();
    let at_local = |date: chrono::NaiveDate, h: u32| {
        date.and_hms_opt(h, 0, 0)
            .and_then(|t| local_to_utc(t, tz))
            .unwrap_or(at)
    };
    if hour >= QUIET_START {
        return at_local(local.date(), QUIET_START);
    }
    if hour < QUIET_END {
        let morning = at_local(local.date(), QUIET_END);
        if morning < due {
            return morning;
        }
        return at_local(local.date() - Duration::days(1), QUIET_START);
    }
    at
}

/// 今この通知を送るべきか
///
/// - 通知時刻（夜中ならずらした時刻）を過ぎていて、期限はまだ来ていない
/// - チャンネル通知は、通知時刻より後に登録された宿題には送らない（登録時のメッセージで分かるため）
fn should_notify(
    due: DateTime<Utc>,
    remind_before: i64,
    created_at: i64,
    now: DateTime<Utc>,
    skip_if_registered_late: bool,
) -> bool {
    let notify_at = notify_time(due, remind_before);
    if now < notify_at || now >= due {
        return false;
    }
    !(skip_if_registered_late && created_at >= notify_at.timestamp())
}

/// 次のチェックで再送してよい送信エラーか
///
/// Discord に届いていないと分かるもの（DNS・接続の失敗、サーバー側の 5xx）だけ再送する。
/// DM 拒否や権限不足は何度送っても失敗するし、タイムアウトは届いていて二重投稿になりうるので再送しない
fn is_retryable(err: &serenity::Error) -> bool {
    match err {
        serenity::Error::Http(HttpError::Request(e)) => e.is_connect(),
        serenity::Error::Http(HttpError::UnsuccessfulRequest(r)) => r.status_code.is_server_error(),
        _ => false,
    }
}

/// 同じ宛先に1通で送る宿題と、その送信済みの記録（宿題 ID・何秒前の通知か）
#[derive(Default)]
struct Batch {
    list: Vec<Homework>,
    claims: Vec<(i64, i64)>,
}

impl Batch {
    fn push(&mut self, hw: &Homework, remind_before: i64) {
        self.claims.push((hw.id, remind_before));
        self.list.push(hw.clone());
    }

    /// 送信済みの記録を取り消して、次のチェックで再送されるようにする
    async fn release(self, db: &Database, target: &str) -> Result<(), Error> {
        for (id, secs) in self.claims {
            db.hw_release_notification(id, target.to_string(), secs)
                .await?;
        }
        Ok(())
    }
}

/// その日が通知しない曜日か（quiet_days のビット: 月曜 = 1 << 0 … 日曜 = 1 << 6）
fn is_quiet_day(quiet_days: u8, date: NaiveDate) -> bool {
    quiet_days & (1 << date.weekday().num_days_from_monday()) != 0
}

/// t 以降で最初の「DM を送ってよい時刻」（7:00〜22:00、通知しない曜日以外）
fn next_allowed(t: DateTime<Utc>, quiet_days: u8) -> Option<DateTime<Utc>> {
    let tz = timezone();
    let at = |date: NaiveDate, h: u32| date.and_hms_opt(h, 0, 0).and_then(|t| local_to_utc(t, tz));
    let mut day = t.with_timezone(&tz).date_naive();
    for i in 0..8 {
        if !is_quiet_day(quiet_days, day) {
            let (start, end) = (at(day, QUIET_END)?, at(day, QUIET_START)?);
            if i > 0 {
                return Some(start);
            }
            if t <= end {
                return Some(t.max(start));
            }
        }
        day = day.succ_opt()?;
    }
    None
}

/// DM で知らせる時刻（期限までに送れなければ None）
///
/// - 夜中は notify_time と同じようにずらす（22 時台 → 22:00、0〜7 時 → 7:00）
/// - 通知しない曜日に当たるときは、その前の通知する日の 22:00 に早める
/// - その時刻より後に登録されたものは、登録後の最初の「送ってよい時刻」に送る
pub fn dm_send_time(
    due: DateTime<Utc>,
    remind_before: i64,
    created_at: i64,
    quiet_days: u8,
) -> Option<DateTime<Utc>> {
    let tz = timezone();
    let mut at = notify_time(due, remind_before);
    let day = at.with_timezone(&tz).date_naive();
    if is_quiet_day(quiet_days, day) {
        let mut prev = day;
        let mut found = None;
        for _ in 0..7 {
            prev = prev.pred_opt()?;
            if !is_quiet_day(quiet_days, prev) {
                found = Some(prev);
                break;
            }
        }
        at = local_to_utc(found?.and_hms_opt(QUIET_START, 0, 0)?, tz)?;
    }
    let created = DateTime::from_timestamp(created_at, 0)?;
    if created > at {
        at = next_allowed(created, quiet_days)?;
    }
    (at < due).then_some(at)
}

/// 今 DM で知らせるべきか
fn dm_due(
    due: DateTime<Utc>,
    remind_before: i64,
    created_at: i64,
    now: DateTime<Utc>,
    quiet_days: u8,
) -> bool {
    dm_send_time(due, remind_before, created_at, quiet_days).is_some_and(|t| now >= t && now < due)
}

fn reminder_line(hw: &Homework) -> String {
    let unix = due_to_utc(&hw.due_date).map(|d| d.timestamp()).unwrap_or(0);
    let done = match hw.kind {
        HwKind::Homework => format!("（完了 {}人）", hw.done_by.len()),
        HwKind::Exam => String::new(),
    };
    format!(
        "`#{}` {}{}｜{} — <t:{unix}:f>（<t:{unix}:R>）{}",
        hw.id,
        if hw.kind == HwKind::Exam { "📝 " } else { "" },
        hw.subject,
        hw.title,
        done
    )
}

/// Discord のメッセージ上限（2000文字）に収める
fn truncate_message(s: String) -> String {
    if s.chars().count() <= 2000 {
        s
    } else {
        format!("{}…", s.chars().take(1990).collect::<String>())
    }
}

/// 通知ロールだけを鳴らす設定（本文中の他のメンションでは通知しない）
pub fn role_allowed_mentions(settings: Option<&HwSettings>) -> CreateAllowedMentions {
    let roles: Vec<RoleId> = settings
        .and_then(|s| s.notify_role_id.as_deref())
        .and_then(|r| r.parse::<u64>().ok())
        .filter(|r| *r > 0)
        .map(RoleId::new)
        .into_iter()
        .collect();
    CreateAllowedMentions::new().roles(roles)
}

/// 本文の先頭に通知ロールのメンションを付ける
pub fn with_role_mention(settings: Option<&HwSettings>, body: String) -> String {
    match settings.and_then(HwSettings::role_mention) {
        Some(mention) => format!("{mention} {body}"),
        None => body,
    }
}

/// 本文に入った URL（宿題の内容に書かれたものなど）のカードを出さないようにする。
/// 埋め込み（Embed）も消えるので、Embed を使うメッセージには使わない
pub fn suppress_link_previews(msg: CreateMessage, hide: bool) -> CreateMessage {
    if hide {
        msg.flags(MessageFlags::SUPPRESS_EMBEDS)
    } else {
        msg
    }
}

/// 期限前の通知。settings はサーバーの設定（DM では None）。通知ロールは
/// 「登録・期限前の通知でもメンション」の設定のときだけ鳴らす。
/// URL のカードはサーバーの設定に従い、DM では出さない
fn reminder_message(
    list: &[Homework],
    header: &str,
    footer: &str,
    settings: Option<&HwSettings>,
    web: Option<&str>,
) -> CreateMessage {
    let link = list
        .first()
        .and_then(|hw| web_button(web, Some(&hw.guild_id), WebTab::Todo));
    let lines: Vec<String> = list.iter().map(reminder_line).collect();
    let body = format!("{header}\n{}\n{footer}", lines.join("\n"));
    let mention = settings.and_then(HwSettings::for_event_mention);
    let msg = CreateMessage::new()
        .content(truncate_message(with_role_mention(mention, body)))
        .allowed_mentions(role_allowed_mentions(mention))
        .components(done_buttons(list, true, link));
    suppress_link_previews(msg, settings.is_none_or(|s| s.hide_link_previews))
}

// ────────────────────────────────────────────────────────────────────────────
// 毎週の宿題
// ────────────────────────────────────────────────────────────────────────────

/// 毎週の宿題の「次の回」がまだ登録されていなければ登録する
pub async fn generate_repeats(db: &Database) -> Result<(), Error> {
    let now = local_now();
    for r in db.hw_repeats(None).await? {
        let Some(time) = parse_time(&r.time) else {
            continue;
        };
        let next = next_weekly(now, r.weekday, time)
            .format(DUE_FORMAT)
            .to_string();
        if r.last_due.as_ref().is_some_and(|last| *last >= next) {
            continue;
        }
        db.hw_repeat_generate(r.id, next).await?;
    }
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// 期限前の通知
// ────────────────────────────────────────────────────────────────────────────

/// 期限前の通知（チャンネル・個人 DM）をまとめて送る
pub async fn check_reminders(
    db: &Database,
    http: &Arc<Http>,
    web: Option<&str>,
) -> Result<(), Error> {
    let now = Utc::now();
    let local = local_now();
    let candidates = db
        .hw_due_between(
            local.format(DUE_FORMAT).to_string(),
            (local + Duration::days(LOOKAHEAD_DAYS))
                .format(DUE_FORMAT)
                .to_string(),
        )
        .await?;
    if candidates.is_empty() {
        return Ok(());
    }

    let mut settings: HashMap<String, HwSettings> = HashMap::new();
    let mut users: HashMap<String, UserSettings> = HashMap::new();
    let mut subscribers: HashMap<String, Vec<(String, i64)>> = HashMap::new();
    // 1回のチェックで同じ宛先への通知は1通にまとめる
    let mut channel_msgs: BTreeMap<(String, String), Batch> = BTreeMap::new();
    let mut dm_msgs: BTreeMap<String, Batch> = BTreeMap::new();

    for hw in &candidates {
        let Some(due) = due_to_utc(&hw.due_date) else {
            continue;
        };

        // 自分だけの宿題・テストは、持ち主に DM で知らせるだけ（チャンネルには出さない）
        if let Some(owner) = hw.owner() {
            let owner = owner.to_string();
            if !users.contains_key(&owner) {
                let u = db.user_settings(owner.clone()).await?;
                users.insert(owner.clone(), u);
            }
            let u = &users[&owner];
            if let Some(secs) = u.remind_before
                && !hw.is_done_by(&owner)
                && dm_due(due, secs, hw.created_at, now, u.quiet_days)
                && db.hw_claim_notification(hw.id, owner.clone(), secs).await?
            {
                dm_msgs.entry(owner).or_default().push(hw, secs);
            }
            continue;
        }

        if !settings.contains_key(&hw.guild_id) {
            let s = db.hw_settings(hw.guild_id.clone()).await?;
            settings.insert(hw.guild_id.clone(), s);
        }
        let s = &settings[&hw.guild_id];
        if let Some(secs) = s.remind_before
            && should_notify(due, secs, hw.created_at, now, true)
            && db
                .hw_claim_notification(hw.id, CHANNEL_TARGET.to_string(), secs)
                .await?
        {
            let channel = s
                .channel_id
                .clone()
                .unwrap_or_else(|| hw.channel_id.clone());
            channel_msgs
                .entry((channel, hw.guild_id.clone()))
                .or_default()
                .push(hw, secs);
        }

        if !subscribers.contains_key(&hw.guild_id) {
            let subs = db.hw_dm_subscribers(hw.guild_id.clone()).await?;
            subscribers.insert(hw.guild_id.clone(), subs);
        }
        for (user_id, secs) in &subscribers[&hw.guild_id] {
            if !users.contains_key(user_id) {
                let u = db.user_settings(user_id.clone()).await?;
                users.insert(user_id.clone(), u);
            }
            let quiet_days = users[user_id].quiet_days;
            if hw.is_done_by(user_id) || !dm_due(due, *secs, hw.created_at, now, quiet_days) {
                continue;
            }
            if db
                .hw_claim_notification(hw.id, user_id.clone(), *secs)
                .await?
            {
                dm_msgs.entry(user_id.clone()).or_default().push(hw, *secs);
            }
        }
    }

    // 接続の失敗などで送れなかったものは、期限が来るまで次のチェックで再送する。
    // DM 拒否などは再送しない（毎分エラーになり続けるのを防ぐ）
    for ((channel, guild_id), batch) in channel_msgs {
        // Web から登録した宿題は投稿先が決まっていないことがある（"0"）
        let Some(id) = channel.parse::<u64>().ok().filter(|id| *id > 0) else {
            continue;
        };
        let msg = reminder_message(
            &batch.list,
            "📚 **宿題・テストが近づいています**",
            "宿題は終わったらボタンか `/hw done` で記録しよう！",
            settings.get(&guild_id),
            web,
        );
        if let Err(e) = ChannelId::new(id).send_message(http, msg).await {
            eprintln!("宿題通知の送信エラー (channel {}): {:?}", channel, e);
            if is_retryable(&e) {
                batch.release(db, CHANNEL_TARGET).await?;
            }
        }
    }
    for (user, batch) in dm_msgs {
        let Some(id) = user.parse::<u64>().ok().filter(|id| *id > 0) else {
            continue;
        };
        let msg = reminder_message(
            &batch.list,
            "📚 **まだ完了になっていない宿題・近づいているテストがあります**",
            "通知の変更: サーバーの宿題は `/hw notify`、自分だけの宿題と通知しない曜日は `/hw me`",
            None,
            web,
        );
        if let Err(e) = UserId::new(id).direct_message(http, msg).await {
            eprintln!("宿題 DM の送信エラー (user {}): {:?}", user, e);
            if is_retryable(&e) {
                batch.release(db, &user).await?;
            }
        }
    }

    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// 毎日のまとめ投稿
// ────────────────────────────────────────────────────────────────────────────

/// 毎日のまとめ投稿（宿題・テスト・タスク）
pub async fn check_summaries(
    db: &Database,
    http: &Arc<Http>,
    web: Option<&str>,
) -> Result<(), Error> {
    let now = local_now();
    let today = now.date();
    let today_str = today.format("%Y-%m-%d").to_string();
    let days_later = |days: i64| {
        (today + Duration::days(days + 1))
            .and_hms_opt(0, 0, 0)
            .unwrap_or(now)
            .format(DUE_FORMAT)
            .to_string()
    };
    let range = |days: i64| HwQuery {
        due_from: Some(now.format(DUE_FORMAT).to_string()),
        due_until: Some(days_later(days)),
        ..Default::default()
    };

    for (s, channel) in db.hw_summary_targets().await? {
        let (Some(time), Some(channel)) = (
            s.summary_time.as_deref().and_then(parse_time),
            channel.parse::<u64>().ok().filter(|id| *id > 0),
        ) else {
            continue;
        };
        if s.last_summary_date.as_deref() == Some(today_str.as_str()) {
            continue;
        }
        let at = today.and_time(time);
        if now < at || now >= at + Duration::minutes(SUMMARY_GRACE_MINUTES) {
            continue;
        }

        // 先に記録して二重投稿を防ぐ
        db.hw_set_last_summary_date(s.guild_id.clone(), Some(today_str.clone()))
            .await?;

        let homework = db
            .hw_list(
                s.guild_id.clone(),
                HwQuery {
                    kind: Some(HwKind::Homework),
                    ..range(SUMMARY_DAYS)
                },
            )
            .await?;
        let exams = db
            .hw_list(
                s.guild_id.clone(),
                HwQuery {
                    kind: Some(HwKind::Exam),
                    ..range(SUMMARY_EXAM_DAYS)
                },
            )
            .await?;
        let tasks = db
            .open_tasks_due_until(s.guild_id.clone(), days_later(SUMMARY_DAYS))
            .await?;

        // ボタンは期限が近い宿題から（最大25個）
        let mut msg = CreateMessage::new()
            .embed(summary_embed(&homework, &exams, &tasks, now))
            .components(done_buttons(
                &homework,
                true,
                web_button(web, Some(&s.guild_id), WebTab::Todo),
            ))
            .allowed_mentions(role_allowed_mentions(Some(&s)));
        // 載せるものがある日だけ通知ロールを鳴らす
        if !(homework.is_empty() && exams.is_empty() && tasks.is_empty())
            && let Some(mention) = s.role_mention()
        {
            msg = msg.content(format!("{mention} 今日のまとめです"));
        }
        if let Err(e) = ChannelId::new(channel).send_message(http, msg).await {
            eprintln!("まとめ投稿の送信エラー (guild {}): {:?}", s.guild_id, e);
            // 投稿時刻から SUMMARY_GRACE_MINUTES 分までは次のチェックで再送する
            if is_retryable(&e) {
                db.hw_set_last_summary_date(s.guild_id.clone(), s.last_summary_date.clone())
                    .await?;
            }
        }
    }
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// 毎日のまとめ（DM、個人の設定）
// ────────────────────────────────────────────────────────────────────────────

/// 個人の設定で「毎日のまとめを DM で」にしている人へ、その人のやることを送る。
/// 自分だけの宿題・テストと、入っているサーバーのまだ終わっていない宿題・近いテスト。
/// 載せるものがない日と、通知しない曜日は送らない
pub async fn check_personal_summaries(
    db: &Database,
    http: &Arc<Http>,
    members: &Members,
    web: Option<&str>,
) -> Result<(), Error> {
    let now = local_now();
    let today = now.date();
    let today_str = today.format("%Y-%m-%d").to_string();
    let days_later = |days: i64| {
        (today + Duration::days(days + 1))
            .and_hms_opt(0, 0, 0)
            .unwrap_or(now)
            .format(DUE_FORMAT)
            .to_string()
    };

    for u in db.user_summary_targets().await? {
        let Some(time) = u.summary_time.as_deref().and_then(parse_time) else {
            continue;
        };
        if u.last_summary_date.as_deref() == Some(today_str.as_str()) {
            continue;
        }
        let at = today.and_time(time);
        if now < at || now >= at + Duration::minutes(SUMMARY_GRACE_MINUTES) {
            continue;
        }
        if u.is_quiet(today.weekday().num_days_from_monday()) {
            continue;
        }
        let Some(uid) = u.user_id.parse::<u64>().ok().filter(|id| *id > 0) else {
            continue;
        };
        // 先に記録して二重送信を防ぐ
        db.user_set_last_summary_date(u.user_id.clone(), Some(today_str.clone()))
            .await?;

        let homework = mine::collect(
            db,
            members,
            &u.user_id,
            HwQuery {
                kind: Some(HwKind::Homework),
                due_from: Some(now.format(DUE_FORMAT).to_string()),
                due_until: Some(days_later(SUMMARY_DAYS)),
                not_done_by: Some(u.user_id.clone()),
                ..Default::default()
            },
        )
        .await?;
        let exams = mine::collect(
            db,
            members,
            &u.user_id,
            HwQuery {
                kind: Some(HwKind::Exam),
                due_from: Some(now.format(DUE_FORMAT).to_string()),
                due_until: Some(days_later(SUMMARY_EXAM_DAYS)),
                ..Default::default()
            },
        )
        .await?;
        if homework.is_empty() && exams.is_empty() {
            continue;
        }

        let buttons: Vec<Homework> = homework.iter().map(|(hw, _)| hw.clone()).collect();
        let msg = CreateMessage::new()
            .embed(personal_summary_embed(&homework, &exams, now))
            .components(done_buttons(
                &buttons,
                true,
                web_button(web, None, WebTab::Todo),
            ))
            .allowed_mentions(CreateAllowedMentions::new());
        if let Err(e) = UserId::new(uid).direct_message(http, msg).await {
            eprintln!("まとめ DM の送信エラー (user {}): {:?}", u.user_id, e);
            // 送る時刻から SUMMARY_GRACE_MINUTES 分までは次のチェックで再送する
            if is_retryable(&e) {
                db.user_set_last_summary_date(u.user_id.clone(), u.last_summary_date.clone())
                    .await?;
            }
        }
    }
    Ok(())
}

/// DM のまとめ・やること一覧の 1 行（どこのものかを最後に付ける）
pub fn mine_line(hw: &Homework, source: Option<&str>) -> String {
    let unix = due_to_utc(&hw.due_date).map(|d| d.timestamp()).unwrap_or(0);
    format!(
        "`#{}` {}{}｜{} — <t:{unix}:f>（<t:{unix}:R>）・{}",
        hw.id,
        if hw.kind == HwKind::Exam { "📝 " } else { "" },
        hw.subject,
        hw.title,
        source.unwrap_or("🔒 自分だけ")
    )
}

fn personal_summary_embed(
    homework: &[MineItem],
    exams: &[MineItem],
    now: NaiveDateTime,
) -> CreateEmbed {
    let today = now.date();
    let title = format!(
        "📅 あなたの今日のまとめ（{}/{} {}）",
        today.month(),
        today.day(),
        WEEKDAYS_JA[today.weekday().num_days_from_monday() as usize]
    );
    let mut embed = CreateEmbed::new().title(title).colour(Colour(0x5865F2));
    let today_str = today.format("%Y-%m-%d").to_string();
    let tomorrow_str = today
        .succ_opt()
        .unwrap_or(today)
        .format("%Y-%m-%d")
        .to_string();
    let mut groups: [(&str, Vec<String>); 3] = [
        ("🔴 今日まで", vec![]),
        ("🟡 明日まで", vec![]),
        ("🟢 1週間以内", vec![]),
    ];
    for (hw, source) in homework {
        let date = hw.due_date.get(..10).unwrap_or("");
        let idx = if date == today_str {
            0
        } else if date == tomorrow_str {
            1
        } else {
            2
        };
        groups[idx].1.push(mine_line(hw, source.as_deref()));
    }
    for (name, lines) in groups {
        if !lines.is_empty() {
            embed = embed.field(name, join_lines(&lines), false);
        }
    }
    if !exams.is_empty() {
        let lines: Vec<String> = exams
            .iter()
            .map(|(hw, source)| mine_line(hw, source.as_deref()))
            .collect();
        embed = embed.field(
            format!("📝 テスト（{}日以内）", SUMMARY_EXAM_DAYS),
            join_lines(&lines),
            false,
        );
    }
    embed.footer(CreateEmbedFooter::new(
        "まだ終わっていないものだけ / ボタンで完了にできます / 時刻・通知しない曜日の変更は /hw me",
    ))
}

/// フィールドの上限（1024文字）を超えないように行をまとめる
fn join_lines(lines: &[String]) -> String {
    let mut value = String::new();
    for (i, line) in lines.iter().enumerate() {
        if value.chars().count() + line.chars().count() > 950 {
            value += &format!("…ほか {} 件", lines.len() - i);
            break;
        }
        value += line;
        value += "\n";
    }
    value
}

fn task_line(task: &Task, now: &str) -> String {
    let due = task.due_date.as_deref().unwrap_or("");
    let unix = due_to_utc(due).map(|d| d.timestamp()).unwrap_or(0);
    let overdue = if due < now {
        "⚠️ 期限切れ "
    } else {
        ""
    };
    let who = if task.assignees.is_empty() {
        String::new()
    } else {
        format!("（担当: {}）", mentions(&task.assignees))
    };
    format!(
        "{overdue}`#{}` {} {}｜{} — <t:{unix}:f>（<t:{unix}:R>）{who}",
        task.id,
        task.status.emoji(),
        task.priority.emoji(),
        task.title,
    )
}

fn summary_embed(
    homework: &[Homework],
    exams: &[Homework],
    tasks: &[Task],
    now: NaiveDateTime,
) -> CreateEmbed {
    let today = now.date();
    let title = format!(
        "📅 今日のまとめ（{}/{} {}）",
        today.month(),
        today.day(),
        WEEKDAYS_JA[today.weekday().num_days_from_monday() as usize]
    );
    let mut embed = CreateEmbed::new().title(title).colour(Colour(0x9B59B6));

    if homework.is_empty() && exams.is_empty() && tasks.is_empty() {
        return embed.description(format!(
            "今後{}日間の宿題・テスト・タスクはありません 🎉",
            SUMMARY_DAYS
        ));
    }

    let today_str = today.format("%Y-%m-%d").to_string();
    let tomorrow_str = today
        .succ_opt()
        .unwrap_or(today)
        .format("%Y-%m-%d")
        .to_string();
    let mut groups: [(&str, Vec<String>); 3] = [
        ("🔴 宿題：今日まで", vec![]),
        ("🟡 宿題：明日まで", vec![]),
        ("🟢 宿題：1週間以内", vec![]),
    ];
    for hw in homework {
        let date = hw.due_date.get(..10).unwrap_or("");
        let idx = if date == today_str {
            0
        } else if date == tomorrow_str {
            1
        } else {
            2
        };
        groups[idx].1.push(reminder_line(hw));
    }

    for (name, lines) in groups {
        if !lines.is_empty() {
            embed = embed.field(name, join_lines(&lines), false);
        }
    }
    if !exams.is_empty() {
        let lines: Vec<String> = exams.iter().map(reminder_line).collect();
        embed = embed.field(
            format!("📝 テスト（{}日以内）", SUMMARY_EXAM_DAYS),
            join_lines(&lines),
            false,
        );
    }
    if !tasks.is_empty() {
        let now_str = now.format(DUE_FORMAT).to_string();
        let lines: Vec<String> = tasks.iter().map(|t| task_line(t, &now_str)).collect();
        embed = embed.field(
            format!("📋 タスク（期限切れ・{}日以内）", SUMMARY_DAYS),
            join_lines(&lines),
            false,
        );
    }
    embed.footer(CreateEmbedFooter::new(
        "ボタンで自分の分を完了にできます / 自分の未完了は /hw todo / 時刻の変更は /hw settings",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M")
            .unwrap()
            .and_utc()
    }

    /// 日本時間（テストでは TIMEZONE 未設定なので Asia/Tokyo）
    fn jst(s: &str) -> DateTime<Utc> {
        local_to_utc(
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap(),
            timezone(),
        )
        .unwrap()
    }

    #[test]
    fn reminders_avoid_the_night() {
        let hour = 3600;
        let day = 24 * hour;
        // 23:59 締め切りの「1日前」は、前日の 23:59 ではなく前日の 22:00
        assert_eq!(
            notify_time(jst("2025-10-10 23:59"), day),
            jst("2025-10-09 22:00")
        );
        // 22 時台・23 時台に当たるものは、その晩の 22:00（1時間前の通知も 22:00）
        assert_eq!(
            notify_time(jst("2025-10-10 23:59"), hour),
            jst("2025-10-10 22:00")
        );
        assert_eq!(
            notify_time(jst("2025-10-10 22:00"), day),
            jst("2025-10-09 22:00")
        );
        // 昼間ならそのまま
        assert_eq!(
            notify_time(jst("2025-10-10 08:30"), day),
            jst("2025-10-09 08:30")
        );
        assert_eq!(
            notify_time(jst("2025-10-10 23:00"), 3 * hour),
            jst("2025-10-10 20:00")
        );
        // 0:00〜7:00 に当たり、朝 7:00 だと締め切りに間に合わないときは、前の晩の 22:00
        assert_eq!(
            notify_time(jst("2025-10-10 06:00"), hour),
            jst("2025-10-09 22:00")
        );
        // 夜中の 2:00 締め切りの「1日前」（前の日の 2:00）→ その朝 7:00
        assert_eq!(
            notify_time(jst("2025-10-10 02:00"), day),
            jst("2025-10-09 07:00")
        );

        // should_notify もずらした時刻で判定する
        let due = jst("2025-10-10 23:59");
        let created = jst("2025-10-01 00:00").timestamp();
        assert!(!should_notify(
            due,
            day,
            created,
            jst("2025-10-09 21:59"),
            true
        ));
        assert!(should_notify(
            due,
            day,
            created,
            jst("2025-10-09 22:00"),
            true
        ));
        // 22:00 より後に登録したものは、登録時のメッセージで分かるのでチャンネルには送らない
        let created_late = jst("2025-10-09 22:30").timestamp();
        assert!(!should_notify(
            due,
            day,
            created_late,
            jst("2025-10-09 22:31"),
            true
        ));
    }

    #[test]
    fn dm_avoids_quiet_days_and_late_hours() {
        let hour = 3600;
        let day = 24 * hour;
        let weekend: u8 = (1 << 5) | (1 << 6);
        let long_ago = jst("2025-10-01 00:00").timestamp();
        // 2025-10-10 は金曜。通知しない曜日がなければ notify_time と同じ
        assert_eq!(
            dm_send_time(jst("2025-10-13 08:30"), day, long_ago, 0),
            Some(jst("2025-10-12 08:30"))
        );
        // 土日は送らない: 月曜 8:30 締め切りの「1日前」（日曜）→ 金曜の 22:00
        assert_eq!(
            dm_send_time(jst("2025-10-13 08:30"), day, long_ago, weekend),
            Some(jst("2025-10-10 22:00"))
        );
        // 日曜 23:59 締め切りの「1日前」（土曜 22:00）→ 金曜の 22:00
        assert_eq!(
            dm_send_time(jst("2025-10-12 23:59"), day, long_ago, weekend),
            Some(jst("2025-10-10 22:00"))
        );
        // 毎日送らない設定なら送らない
        assert_eq!(
            dm_send_time(jst("2025-10-13 08:30"), day, long_ago, 0x7f),
            None
        );

        // 予定より後に登録されたら、登録後の最初の「送ってよい時刻」
        // 水曜 23:30 に登録、木曜 8:30 締め切り → 木曜 7:00（夜中には送らない）
        assert_eq!(
            dm_send_time(
                jst("2025-10-09 08:30"),
                day,
                jst("2025-10-08 23:30").timestamp(),
                0
            ),
            Some(jst("2025-10-09 07:00"))
        );
        // 昼に登録したらすぐ
        assert_eq!(
            dm_send_time(
                jst("2025-10-09 08:30"),
                day,
                jst("2025-10-08 15:00").timestamp(),
                0
            ),
            Some(jst("2025-10-08 15:00"))
        );
        // 土曜に登録、月曜 8:30 締め切り（土日は送らない）→ 月曜 7:00
        assert_eq!(
            dm_send_time(
                jst("2025-10-13 08:30"),
                day,
                jst("2025-10-11 10:00").timestamp(),
                weekend
            ),
            Some(jst("2025-10-13 07:00"))
        );
        // 送ってよい時刻が締め切りより後なら送らない
        assert_eq!(
            dm_send_time(
                jst("2025-10-12 20:00"),
                day,
                jst("2025-10-12 10:00").timestamp(),
                weekend
            ),
            None
        );

        // dm_due は送る時刻〜締め切りのあいだだけ true
        let due = jst("2025-10-13 08:30");
        assert!(!dm_due(
            due,
            day,
            long_ago,
            jst("2025-10-10 21:59"),
            weekend
        ));
        assert!(dm_due(due, day, long_ago, jst("2025-10-10 22:00"), weekend));
        assert!(!dm_due(
            due,
            day,
            long_ago,
            jst("2025-10-13 08:30"),
            weekend
        ));
    }

    #[test]
    fn notify_window() {
        let due = utc("2025-10-10 09:00");
        let created = utc("2025-10-01 00:00").timestamp();
        let day = 24 * 3600;

        assert!(!should_notify(
            due,
            day,
            created,
            utc("2025-10-09 08:59"),
            true
        ));
        assert!(should_notify(
            due,
            day,
            created,
            utc("2025-10-09 09:00"),
            true
        ));
        assert!(should_notify(
            due,
            day,
            created,
            utc("2025-10-10 08:59"),
            true
        ));
        assert!(!should_notify(
            due,
            day,
            created,
            utc("2025-10-10 09:00"),
            true
        ));
    }

    #[test]
    fn late_registration_skips_channel_but_not_dm() {
        let due = utc("2025-10-10 09:00");
        let created = utc("2025-10-09 20:00").timestamp();
        let now = utc("2025-10-09 20:01");
        let day = 24 * 3600;

        assert!(!should_notify(due, day, created, now, true));
        assert!(should_notify(due, day, created, now, false));
    }

    fn hw(id: i64, kind: HwKind, due: &str) -> Homework {
        Homework {
            id,
            kind,
            guild_id: "G".into(),
            channel_id: "1".into(),
            created_by: "1".into(),
            subject: "数学".into(),
            title: format!("課題{id}"),
            description: None,
            due_date: due.into(),
            created_at: 0,
            done_by: vec![],
            repeat_id: None,
        }
    }

    fn task(id: i64, due: &str) -> Task {
        Task {
            id,
            user_id: "1".into(),
            guild_id: "G".into(),
            title: format!("タスク{id}"),
            description: None,
            status: crate::models::TaskStatus::Pending,
            priority: crate::models::Priority::High,
            due_date: Some(due.into()),
            created_at: String::new(),
            channel_id: None,
            reminders: vec![],
            discord_event_id: None,
            assignees: vec!["7".into()],
        }
    }

    fn embed_json(embed: CreateEmbed) -> serde_json::Value {
        serde_json::to_value(embed).unwrap()
    }

    #[test]
    fn summary_groups_homework_exams_and_tasks() {
        // 2025-10-09 は木曜日
        let now =
            chrono::NaiveDateTime::parse_from_str("2025-10-09 21:00", "%Y-%m-%d %H:%M").unwrap();
        let homework = [
            hw(1, HwKind::Homework, "2025-10-09 23:59"),
            hw(2, HwKind::Homework, "2025-10-10 08:30"),
            hw(3, HwKind::Homework, "2025-10-14 08:30"),
        ];
        let exams = [hw(4, HwKind::Exam, "2025-10-20 10:40")];
        let tasks = [task(5, "2025-10-01 00:00"), task(6, "2025-10-11 12:00")];

        let json = embed_json(summary_embed(&homework, &exams, &tasks, now));
        assert_eq!(json["title"], "📅 今日のまとめ（10/9 木）");
        let fields = json["fields"].as_array().unwrap();
        let names: Vec<_> = fields.iter().map(|f| f["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "🔴 宿題：今日まで",
                "🟡 宿題：明日まで",
                "🟢 宿題：1週間以内",
                "📝 テスト（14日以内）",
                "📋 タスク（期限切れ・7日以内）",
            ]
        );
        let task_field = fields[4]["value"].as_str().unwrap();
        assert!(task_field.contains("⚠️ 期限切れ `#5`"));
        assert!(task_field.contains("`#6`") && !task_field.contains("⚠️ 期限切れ `#6`"));
        assert!(task_field.contains("担当: <@7>"));
    }

    #[test]
    fn summary_says_so_when_empty() {
        let now =
            chrono::NaiveDateTime::parse_from_str("2025-10-09 21:00", "%Y-%m-%d %H:%M").unwrap();
        let json = embed_json(summary_embed(&[], &[], &[], now));
        assert!(json["description"].as_str().unwrap().contains("ありません"));
        assert!(
            json.get("fields")
                .is_none_or(|f| f.as_array().is_some_and(|a| a.is_empty()))
        );
    }

    #[test]
    fn reminder_pings_only_the_notify_role() {
        let mut settings = HwSettings::default_for("G".into());
        settings.notify_role_id = Some("777".into());
        // タイトルに別のロールや @everyone が書かれていても鳴らさない
        let mut item = hw(1, HwKind::Homework, "2999-01-01 08:30");
        item.title = "<@&999> @everyone 課題".into();

        let json = serde_json::to_value(reminder_message(
            &[item.clone()],
            "見出し",
            "フッター",
            Some(&settings),
            Some("https://hw.example.com"),
        ))
        .unwrap();
        // 完了ボタンの後ろに「Web で開く」
        let buttons = &json["components"][0]["components"];
        assert_eq!(buttons[0]["custom_id"], "hwdone:G:1");
        assert_eq!(
            buttons[1]["url"],
            "https://hw.example.com/?guild=G&tab=todo"
        );
        // 初期値（まとめ投稿だけ）では期限前の通知でロールを鳴らさない
        assert!(json["content"].as_str().unwrap().starts_with("見出し"));
        assert_eq!(json["allowed_mentions"]["roles"], serde_json::json!([]));
        assert_eq!(json["allowed_mentions"]["parse"], serde_json::json!([]));

        // 「登録・期限前の通知でも」の設定なら通知ロールだけ鳴らす
        let mut all = settings.clone();
        all.mention_all = true;
        let json = serde_json::to_value(reminder_message(
            &[item.clone()],
            "見出し",
            "フッター",
            Some(&all),
            None,
        ))
        .unwrap();
        assert!(
            json["content"]
                .as_str()
                .unwrap()
                .starts_with("<@&777> 見出し")
        );
        assert_eq!(
            json["allowed_mentions"]["roles"],
            serde_json::json!(["777"])
        );
        assert_eq!(json["allowed_mentions"]["parse"], serde_json::json!([]));
        // 内容に URL があってもカードを出さない（初期値）
        assert_eq!(json["flags"], 4);

        // 設定で「出す」にしたらフラグなし
        let mut show = settings.clone();
        show.hide_link_previews = false;
        let json = serde_json::to_value(reminder_message(
            &[item.clone()],
            "見出し",
            "フッター",
            Some(&show),
            None,
        ))
        .unwrap();
        assert!(json.get("flags").is_none_or(|f| f.is_null()));

        // ロール未設定・DM では誰も鳴らさない
        let json =
            serde_json::to_value(reminder_message(&[item], "見出し", "フッター", None, None))
                .unwrap();
        // DM でもカードは出さない
        assert_eq!(json["flags"], 4);
        // Web ダッシュボードが無効ならリンクなし
        assert_eq!(
            json["components"][0]["components"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(json["content"].as_str().unwrap().starts_with("見出し"));
        assert_eq!(json["allowed_mentions"]["roles"], serde_json::json!([]));
        assert_eq!(json["allowed_mentions"]["parse"], serde_json::json!([]));
    }

    #[test]
    fn join_lines_stays_within_field_limit() {
        let lines: Vec<String> = (0..100)
            .map(|i| format!("{i:03} {}", "あ".repeat(40)))
            .collect();
        let value = join_lines(&lines);
        assert!(value.chars().count() <= 1024);
        assert!(value.contains("…ほか"));
    }

    /// Discord の代わりに、決めたステータスを返して投稿の回数を数えるサーバー
    async fn fake_discord(
        listener: tokio::net::TcpListener,
        status: u16,
    ) -> (
        Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::{Json, http::StatusCode, http::Uri};
        let posts = Arc::new(std::sync::Mutex::new(vec![]));
        let seen = Arc::clone(&posts);
        let app = axum::Router::new().fallback(move |uri: Uri| {
            let seen = Arc::clone(&seen);
            async move {
                // DM は先にチャンネルを開いてから投稿する
                if uri.path().ends_with("/users/@me/channels") {
                    let dm = serde_json::json!({
                        "id": "77", "type": 1,
                        "recipients": [{"id": "7", "username": "u", "discriminator": "0", "avatar": null}],
                    });
                    return (StatusCode::OK, Json(dm));
                }
                seen.lock().unwrap().push(uri.path().to_string());
                (
                    StatusCode::from_u16(status).unwrap(),
                    Json(serde_json::json!({"code": 0, "message": "test"})),
                )
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (posts, server)
    }

    struct Fixture {
        db: Database,
        http: Arc<Http>,
        addr: std::net::SocketAddr,
        path: std::path::PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_file(&self.path).ok();
        }
    }

    impl Fixture {
        /// チャンネル通知・DM・まとめ投稿がどれも送る時刻になっている状態
        async fn new(name: &str) -> (Self, tokio::net::TcpListener) {
            const WEEK: i64 = 7 * 24 * 3600;
            let path =
                std::env::temp_dir().join(format!("task_bot_{name}_{}.db", std::process::id()));
            std::fs::remove_file(&path).ok();
            let db = Database::new(path.to_str().unwrap()).unwrap();
            db.init().unwrap();
            let due = (local_now() + Duration::days(3)).format(DUE_FORMAT);
            db.hw_add(crate::models::NewHomework {
                kind: HwKind::Homework,
                guild_id: "1".into(),
                channel_id: "10".into(),
                created_by: "1".into(),
                subject: "数学".into(),
                title: "ワーク".into(),
                description: None,
                due_date: due.to_string(),
                repeat_id: None,
            })
            .await
            .unwrap();
            db.hw_set_dm("1".into(), "7".into(), Some(WEEK))
                .await
                .unwrap();
            // 通知時刻より前に登録されたことにする
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute("UPDATE homework SET created_at = 0", [])
                .unwrap();
            let patch = crate::models::HwSettingsPatch {
                remind_before: Some(Some(WEEK)),
                summary_time: Some(Some(local_now().format("%H:%M").to_string())),
                ..Default::default()
            };
            db.hw_update_settings("1".into(), patch).await.unwrap();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let http = serenity::HttpBuilder::new("test")
                .proxy(format!("http://{addr}"))
                .ratelimiter_disabled(true)
                .build();
            let fixture = Self {
                db,
                http: Arc::new(http),
                addr,
                path,
            };
            (fixture, listener)
        }

        async fn check(&self) {
            check_reminders(&self.db, &self.http, None).await.unwrap();
            check_summaries(&self.db, &self.http, None).await.unwrap();
        }
    }

    /// チャンネル通知とまとめ投稿（10）が2通、DM（77）が1通
    fn assert_all_sent_once(posts: &std::sync::Mutex<Vec<String>>) {
        let posts = posts.lock().unwrap();
        let count = |channel: &str| posts.iter().filter(|p| p.contains(channel)).count();
        assert_eq!(count("/channels/10/messages"), 2, "{posts:?}");
        assert_eq!(count("/channels/77/messages"), 1, "{posts:?}");
        assert_eq!(posts.len(), 3, "{posts:?}");
    }

    #[tokio::test]
    async fn connection_failure_is_resent_once_after_recovery() {
        let (f, listener) = Fixture::new("connect").await;
        drop(listener); // つながらない状態
        f.check().await;
        f.check().await;

        let listener = tokio::net::TcpListener::bind(f.addr).await.unwrap();
        let (posts, server) = fake_discord(listener, 200).await;
        f.check().await;
        f.check().await;
        assert_all_sent_once(&posts);
        server.abort();
    }

    #[tokio::test]
    async fn rejected_messages_are_not_resent() {
        let (f, listener) = Fixture::new("rejected").await;
        let (posts, server) = fake_discord(listener, 403).await;
        f.check().await;
        f.check().await;
        assert_all_sent_once(&posts);
        server.abort();
    }

    #[tokio::test]
    async fn server_errors_are_resent() {
        let (f, listener) = Fixture::new("server_error").await;
        let (posts, server) = fake_discord(listener, 503).await;
        f.check().await;
        let first = posts.lock().unwrap().len();
        assert!(first >= 3);
        f.check().await;
        assert_eq!(posts.lock().unwrap().len(), first * 2);
        server.abort();
    }
    /// 自分だけの宿題の通知と、個人のまとめも、つながらなかったら1回だけ再送する
    #[tokio::test]
    async fn personal_messages_are_resent_once_after_recovery() {
        const WEEK: i64 = 7 * 24 * 3600;
        let (f, listener) = Fixture::new("personal").await;
        let due = (local_now() + Duration::days(3)).format(DUE_FORMAT);
        f.db.hw_add(crate::models::NewHomework {
            kind: HwKind::Homework,
            guild_id: crate::models::personal_space("8"),
            channel_id: "0".into(),
            created_by: "8".into(),
            subject: "塾".into(),
            title: "英単語".into(),
            description: None,
            due_date: due.to_string(),
            repeat_id: None,
        })
        .await
        .unwrap();
        rusqlite::Connection::open(&f.path)
            .unwrap()
            .execute("UPDATE homework SET created_at = 0", [])
            .unwrap();
        let patch = crate::models::UserSettingsPatch {
            remind_before: Some(Some(WEEK)),
            summary_time: Some(Some(local_now().format("%H:%M").to_string())),
            ..Default::default()
        };
        f.db.user_update_settings("8".into(), patch).await.unwrap();
        let members = Members::new(Arc::clone(&f.http), Arc::new(serenity::Cache::new()));
        let check = async || {
            f.check().await;
            check_personal_summaries(&f.db, &f.http, &members, None)
                .await
                .unwrap();
        };

        drop(listener); // つながらない状態
        check().await;
        check().await;
        let listener = tokio::net::TcpListener::bind(f.addr).await.unwrap();
        let (posts, server) = fake_discord(listener, 200).await;
        check().await;
        check().await;
        // DM: サーバーの宿題の通知・自分だけの宿題の通知・個人のまとめ
        let posts = posts.lock().unwrap();
        let dms = posts.iter().filter(|p| p.contains("/channels/77/")).count();
        assert_eq!((dms, posts.len()), (3, 5), "{posts:?}");
        server.abort();
    }
}

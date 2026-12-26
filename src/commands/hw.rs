use poise::serenity_prelude::{
    self as serenity, AutocompleteChoice, ButtonStyle, Colour, ComponentInteraction,
    CreateActionRow, CreateAllowedMentions, CreateButton, CreateEmbed, CreateInteractionResponse,
    CreateInteractionResponseMessage, EditRole, RoleId,
};

use super::{
    WebTab, bot_guild, build_pages, ctx_web_button, due_help, gcal_button, link_row,
    parse_due_with, reply_ephemeral, send_paginated, truncate, web_button,
};
use crate::{
    Context, Data, Error,
    db::HwEdit,
    hw_notify::{role_allowed_mentions, with_role_mention},
    mine::{self, MineItem},
    models::{
        Homework, HwKind, HwQuery, HwRepeat, HwSettings, HwSettingsPatch, NewHomework,
        UserSettings, UserSettingsPatch, WEEKDAYS_JA, format_quiet_days, parse_quiet_days,
        personal_owner, personal_space,
    },
    stats::{self, StatsPeriod},
    time::{DUE_FORMAT, format_due, format_duration, local_now, next_weekly, parse_time, timezone},
};

/// `/hw todo` に表示する期限切れの範囲（日）
const TODO_OVERDUE_DAYS: i64 = 7;

// ────────────────────────────────────────────────────────────────────────────
// Choice parameter / helper
// ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, poise::ChoiceParameter)]
pub enum HwRemindChoice {
    #[name = "オフ"]
    Off,
    #[name = "1時間前"]
    OneHour,
    #[name = "3時間前"]
    ThreeHours,
    #[name = "6時間前"]
    SixHours,
    #[name = "1日前"]
    OneDay,
    #[name = "2日前"]
    TwoDays,
    #[name = "1週間前"]
    OneWeek,
}

impl HwRemindChoice {
    fn to_seconds(&self) -> Option<i64> {
        match self {
            Self::Off => None,
            Self::OneHour => Some(3600),
            Self::ThreeHours => Some(3 * 3600),
            Self::SixHours => Some(6 * 3600),
            Self::OneDay => Some(24 * 3600),
            Self::TwoDays => Some(2 * 24 * 3600),
            Self::OneWeek => Some(7 * 24 * 3600),
        }
    }
}

#[derive(Debug, poise::ChoiceParameter)]
pub enum WeekdayChoice {
    #[name = "月曜日"]
    Mon,
    #[name = "火曜日"]
    Tue,
    #[name = "水曜日"]
    Wed,
    #[name = "木曜日"]
    Thu,
    #[name = "金曜日"]
    Fri,
    #[name = "土曜日"]
    Sat,
    #[name = "日曜日"]
    Sun,
}

impl WeekdayChoice {
    fn index(&self) -> u32 {
        match self {
            Self::Mon => 0,
            Self::Tue => 1,
            Self::Wed => 2,
            Self::Thu => 3,
            Self::Fri => 4,
            Self::Sat => 5,
            Self::Sun => 6,
        }
    }
}

fn format_remind(secs: Option<i64>) -> String {
    secs.map(format_duration)
        .unwrap_or_else(|| "オフ".to_string())
}

async fn reply_hw_not_found(ctx: Context<'_>, id: i64) -> Result<(), Error> {
    reply_ephemeral(ctx, format!("宿題・テスト #{} が見つかりません。", id)).await
}

/// コマンドを使った人の「自分だけのスペース」
fn my_space(ctx: Context<'_>) -> String {
    personal_space(&ctx.author().id.to_string())
}

/// 新しく登録する場所。ボットのいるサーバーで private でなければそのサーバー、
/// それ以外（private・DM・ボットのいないサーバー）は自分だけのスペース
fn target_space(ctx: Context<'_>, private: bool) -> String {
    match bot_guild(ctx) {
        Some(g) if !private => g.to_string(),
        _ => my_space(ctx),
    }
}

/// 一覧を出す場所（ボットのいるサーバーならそのサーバー、DM などでは自分だけのスペース）
fn list_space(ctx: Context<'_>) -> String {
    target_space(ctx, false)
}

/// ID で宿題・テストを探す。見てよいものだけ返す:
/// - 自分だけのもの（どこからでも）
/// - サーバーで使ったときは、そのサーバーのもの
/// - DM などで使ったときは、自分が入っているサーバーのもの
async fn find_hw(ctx: Context<'_>, id: i64) -> Result<Option<Homework>, Error> {
    let Some(hw) = ctx.data().db.hw_get_any(id).await? else {
        return Ok(None);
    };
    let me = ctx.author().id.to_string();
    let visible = match (personal_owner(&hw.guild_id), bot_guild(ctx)) {
        (Some(owner), _) => owner == me,
        (None, Some(g)) => hw.guild_id == g.to_string(),
        (None, None) => mine::can_see(&ctx.data().members, &hw, &me).await,
    };
    Ok(visible.then_some(hw))
}

/// やること一覧など、自分に関係するもの: サーバーではそのサーバーと自分だけの分、
/// DM などでは自分だけの分と、自分が入っているサーバーの分（サーバー名付き）
async fn my_items(ctx: Context<'_>, query: HwQuery) -> Result<Vec<MineItem>, Error> {
    let db = &ctx.data().db;
    match bot_guild(ctx) {
        Some(g) => {
            let mut items: Vec<MineItem> = db
                .hw_list(g.to_string(), query.clone())
                .await?
                .into_iter()
                .chain(db.hw_list(my_space(ctx), query.clone()).await?)
                .map(|hw| (hw, None))
                .collect();
            mine::sort(&mut items, query.newest_first);
            Ok(items)
        }
        None => {
            let me = ctx.author().id.to_string();
            mine::collect(db, &ctx.data().members, &me, query).await
        }
    }
}

/// 登録者か「メッセージの管理」権限がある人か
async fn can_modify(ctx: Context<'_>, created_by: &str) -> bool {
    created_by == ctx.author().id.to_string()
        || ctx
            .author_member()
            .await
            .and_then(|m| m.permissions)
            .is_some_and(|p| p.manage_messages())
}

/// 一覧の1件分の表示（viewer が完了済みかも表示する）。
/// 自分だけのものには 🔒、server を渡すとどのサーバーのものかも付ける
fn hw_field(hw: &Homework, viewer: &str, server: Option<&str>) -> (String, String) {
    let repeat = if hw.repeat_id.is_some() { "🔁 " } else { "" };
    let lock = if hw.owner().is_some() { "🔒 " } else { "" };
    let (name, mut value) = match hw.kind {
        HwKind::Homework => {
            let mine = if hw.is_done_by(viewer) { "✅" } else { "⬜" };
            let done = if hw.owner().is_some() {
                "自分だけ".to_string()
            } else {
                format!("完了 {}人", hw.done_by.len())
            };
            (
                format!(
                    "{} [{}] {}{}{}",
                    mine,
                    hw.id,
                    lock,
                    repeat,
                    truncate(&hw.label(), 80)
                ),
                format!("期限: {} | {}", format_due(Some(&hw.due_date)), done),
            )
        }
        HwKind::Exam => (
            format!("[{}] {}{}", hw.id, lock, truncate(&hw.label(), 80)),
            format!("日時: {}", format_due(Some(&hw.due_date))),
        ),
    };
    if let Some(server) = server {
        value += &format!(" | {}", truncate(server, 40));
    }
    (name, value)
}

fn hw_embed(hw: &Homework, title: &str, colour: Colour) -> CreateEmbed {
    let mut embed = CreateEmbed::new()
        .title(title)
        .colour(colour)
        .field("ID", hw.id.to_string(), true)
        .field("科目", &hw.subject, true)
        .field(
            if hw.kind == HwKind::Exam {
                "日時"
            } else {
                "期限"
            },
            format_due(Some(&hw.due_date)),
            true,
        )
        .field("内容", &hw.title, false)
        .field("メモ", hw.description.as_deref().unwrap_or("なし"), false);
    if hw.owner().is_some() {
        embed = embed.field("見える人", "🔒 自分だけ（他の人には見えません）", true);
        if hw.kind == HwKind::Homework {
            embed = embed.field(
                "状態",
                if hw.done_by.is_empty() {
                    "未完了"
                } else {
                    "✅ 完了"
                },
                true,
            );
        }
    } else {
        embed = embed.field("登録者", format!("<@{}>", hw.created_by), true);
    }

    if hw.kind == HwKind::Homework && hw.owner().is_none() {
        let done = match hw.done_by.len() {
            0 => "まだいません".to_string(),
            n if n <= 30 => format!(
                "{}人: {}",
                n,
                hw.done_by
                    .iter()
                    .map(|u| format!("<@{u}>"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            n => format!("{}人", n),
        };
        embed = embed.field("完了", done, true);
    }
    if let Some(rid) = hw.repeat_id {
        embed = embed.field(
            "毎週",
            format!("🔁 毎週の宿題 #{} から自動登録", rid),
            false,
        );
    }
    embed
}

// ────────────────────────────────────────────────────────────────────────────
// 完了ボタン
// ────────────────────────────────────────────────────────────────────────────

const DONE_PREFIX: &str = "hwdone";
const UNDO_PREFIX: &str = "hwundo";

fn button_id(prefix: &str, hw: &Homework) -> String {
    format!("{prefix}:{}:{}", hw.guild_id, hw.id)
}

/// 宿題の「完了」ボタン（テストには付けない）。links（「Web で開く」など）を渡すと最後に付ける。
/// メッセージのボタンは最大25個なので、超える分は省く
pub fn done_buttons(
    list: &[Homework],
    with_label: bool,
    links: impl IntoIterator<Item = CreateButton>,
) -> Vec<CreateActionRow> {
    let links: Vec<CreateButton> = links.into_iter().collect();
    let limit = 25usize.saturating_sub(links.len());
    let mut buttons: Vec<CreateButton> = list
        .iter()
        .filter(|hw| hw.kind == HwKind::Homework)
        .take(limit)
        .map(|hw| {
            let label = if with_label {
                truncate(&format!("完了 #{} {}", hw.id, hw.subject), 80)
            } else {
                "完了にする".to_string()
            };
            CreateButton::new(button_id(DONE_PREFIX, hw))
                .style(ButtonStyle::Success)
                .emoji('✅')
                .label(label)
        })
        .collect();
    buttons.extend(links);
    buttons
        .chunks(5)
        .map(|row| CreateActionRow::Buttons(row.to_vec()))
        .collect()
}

/// 完了・取り消しボタンが押されたときの処理（メッセージが古くても、DM でも動く）
pub async fn handle_component(
    ctx: &serenity::Context,
    data: &Data,
    interaction: &ComponentInteraction,
) -> Result<(), Error> {
    if let Some(action) = interaction.data.custom_id.strip_prefix(ROLE_PREFIX) {
        return handle_role_button(ctx, data, interaction, action).await;
    }
    let mut parts = interaction.data.custom_id.split(':');
    let (Some(prefix), Some(guild_id), Some(id)) = (parts.next(), parts.next(), parts.next())
    else {
        return Ok(());
    };
    let done = match prefix {
        DONE_PREFIX => true,
        UNDO_PREFIX => false,
        _ => return Ok(()),
    };
    let Ok(id) = id.parse::<i64>() else {
        return Ok(());
    };
    let user = interaction.user.id.to_string();
    // 自分だけの宿題は、持ち主だけが押せる
    if let Some(owner) = personal_owner(guild_id) {
        if owner != user {
            return Ok(());
        }
    } else if interaction
        .guild_id
        .is_some_and(|g| g.to_string() != guild_id)
    {
        // サーバー内で押された場合は、そのサーバーの宿題のボタンだけ受け付ける
        return Ok(());
    }

    let changed = data
        .db
        .hw_set_done(id, guild_id.to_string(), user, done)
        .await?;
    let hw = data.db.hw_get(id, guild_id.to_string()).await?;

    let mut reply = CreateInteractionResponseMessage::new().ephemeral(true);
    reply = match (hw, changed) {
        (Some(hw), Some(changed)) => {
            let content = match (done, changed) {
                (true, true) if hw.owner().is_some() => {
                    format!("✅ #{} {} を完了にしました！", hw.id, hw.label())
                }
                (true, true) => format!(
                    "✅ #{} {} を完了にしました！（完了 {}人）",
                    hw.id,
                    hw.label(),
                    hw.done_by.len()
                ),
                (true, false) => format!("#{} {} はもう完了になっています。", hw.id, hw.label()),
                (false, true) => format!("↩️ #{} {} を未完了に戻しました。", hw.id, hw.label()),
                (false, false) => format!("#{} {} はまだ完了になっていません。", hw.id, hw.label()),
            };
            let mut reply = reply.content(content);
            if done {
                reply = reply.components(vec![CreateActionRow::Buttons(vec![
                    CreateButton::new(button_id(UNDO_PREFIX, &hw))
                        .style(ButtonStyle::Secondary)
                        .label("取り消す"),
                ])]);
            }
            reply
        }
        _ => reply.content(format!(
            "宿題 #{} が見つかりません（削除された可能性があります）。",
            id
        )),
    };

    interaction
        .create_response(ctx, CreateInteractionResponse::Message(reply))
        .await?;
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// Autocomplete
// ────────────────────────────────────────────────────────────────────────────

async fn ac_subject(ctx: Context<'_>, partial: &str) -> Vec<String> {
    let db = &ctx.data().db;
    let mut subjects = db.hw_subjects(list_space(ctx)).await.unwrap_or_default();
    if bot_guild(ctx).is_some() {
        for s in db.hw_subjects(my_space(ctx)).await.unwrap_or_default() {
            if !subjects.contains(&s) {
                subjects.push(s);
            }
        }
    }
    subjects
        .into_iter()
        .filter(|s| s.contains(partial))
        .take(25)
        .collect()
}

async fn ac_homework(ctx: Context<'_>, partial: &str, query: HwQuery) -> Vec<AutocompleteChoice> {
    let items = my_items(ctx, query).await.unwrap_or_default();
    items
        .into_iter()
        .map(|(hw, server)| {
            let due = hw
                .due_date
                .get(5..)
                .unwrap_or(&hw.due_date)
                .replace('-', "/");
            let lock = if hw.owner().is_some() { "🔒 " } else { "" };
            let server = server.map(|s| format!("・{s}")).unwrap_or_default();
            let label = truncate(
                &format!("#{} {lock}{} (〆 {due}){server}", hw.id, hw.label()),
                100,
            );
            (label, hw.id)
        })
        .filter(|(label, _)| label.contains(partial))
        .take(25)
        .map(|(label, id)| AutocompleteChoice::new(label, id))
        .collect()
}

/// 1件の宿題・テストに付けるリンク（Googleカレンダーに追加・Web で開く）
fn hw_links(ctx: Context<'_>, hw: &Homework) -> Vec<CreateButton> {
    let web = ctx.data().web_url.as_deref();
    [
        gcal_button(hw, web),
        // その宿題がある場所（サーバー・自分だけ）を開く
        web_button(web, Some(&hw.guild_id), WebTab::from(hw.kind)),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn recent_from() -> String {
    (local_now() - chrono::Duration::days(TODO_OVERDUE_DAYS))
        .format(DUE_FORMAT)
        .to_string()
}

/// 自分が未完了の宿題（最近の期限切れを含む）
async fn ac_my_todo(ctx: Context<'_>, partial: &str) -> Vec<AutocompleteChoice> {
    let query = HwQuery {
        kind: Some(HwKind::Homework),
        due_from: Some(recent_from()),
        not_done_by: Some(ctx.author().id.to_string()),
        ..Default::default()
    };
    ac_homework(ctx, partial, query).await
}

/// 自分が完了済みの宿題（新しい順）
async fn ac_my_done(ctx: Context<'_>, partial: &str) -> Vec<AutocompleteChoice> {
    let query = HwQuery {
        kind: Some(HwKind::Homework),
        done_by: Some(ctx.author().id.to_string()),
        newest_first: true,
        ..Default::default()
    };
    ac_homework(ctx, partial, query).await
}

/// 最近〜今後の宿題・テストすべて
async fn ac_any(ctx: Context<'_>, partial: &str) -> Vec<AutocompleteChoice> {
    let query = HwQuery {
        due_from: Some(recent_from()),
        ..Default::default()
    };
    ac_homework(ctx, partial, query).await
}

async fn ac_repeat(ctx: Context<'_>, partial: &str) -> Vec<AutocompleteChoice> {
    let db = &ctx.data().db;
    let mut list = db
        .hw_repeats(Some(list_space(ctx)))
        .await
        .unwrap_or_default();
    if bot_guild(ctx).is_some() {
        list.extend(db.hw_repeats(Some(my_space(ctx))).await.unwrap_or_default());
    }
    list.into_iter()
        .map(|r| (truncate(&repeat_label(&r), 100), r.id))
        .filter(|(label, _)| label.contains(partial))
        .take(25)
        .map(|(label, id)| AutocompleteChoice::new(label, id))
        .collect()
}

fn repeat_label(r: &HwRepeat) -> String {
    format!(
        "#{} {}毎週{}曜 {} {}｜{}",
        r.id,
        if personal_owner(&r.guild_id).is_some() {
            "🔒 "
        } else {
            ""
        },
        WEEKDAYS_JA[r.weekday as usize % 7],
        r.time,
        r.subject,
        r.title
    )
}

// ────────────────────────────────────────────────────────────────────────────
// Command group
// ────────────────────────────────────────────────────────────────────────────

/// 宿題の管理（サーバーではみんなで共有、private や DM では自分だけ）
#[poise::command(
    slash_command,
    subcommands(
        "add", "copy", "todo", "list", "share", "done", "undo", "view", "edit", "delete", "exam",
        "repeat", "stats", "me", "settings", "notify", "role"
    )
)]
pub async fn hw(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// /hw add
// ────────────────────────────────────────────────────────────────────────────

/// 宿題を登録する（サーバーのみんなに共有。private:true や DM では自分だけ）
#[poise::command(slash_command)]
pub async fn add(
    ctx: Context<'_>,
    #[description = "科目（例: 数学）"]
    #[autocomplete = "ac_subject"]
    #[max_length = 30]
    subject: String,
    #[description = "内容（例: 問題集 p.32〜35）"]
    #[max_length = 100]
    title: String,
    #[description = "期限（例: 明日 / 金曜 / 12/5 13:00）"] due: String,
    #[description = "メモ（提出方法・リンクなど）"]
    #[max_length = 1000]
    memo: Option<String>,
    #[description = "自分だけの宿題にする（他の人には見えない。DM では常に自分だけ）"]
    private: Option<bool>,
) -> Result<(), Error> {
    register(
        ctx,
        HwKind::Homework,
        subject,
        title,
        due,
        memo,
        private.unwrap_or(false),
    )
    .await
}

async fn register(
    ctx: Context<'_>,
    kind: HwKind,
    subject: String,
    title: String,
    due: String,
    memo: Option<String>,
    private: bool,
) -> Result<(), Error> {
    let guild_id = target_space(ctx, private);
    let personal = personal_owner(&guild_id).is_some();
    let db = &ctx.data().db;
    let Some(due_date) = require_valid_due!(ctx, guild_id, Some(due)) else {
        return Ok(());
    };
    // 3秒以内に応答しないと Discord 側で失敗表示になり、再実行で二重登録されやすいので先に応答しておく。
    // 自分だけの宿題は、他の人に見えないよう最初から自分にだけ表示する
    if personal {
        ctx.defer_ephemeral().await?;
    } else {
        ctx.defer().await?;
    }

    let (id, created) = db
        .hw_add(NewHomework {
            kind,
            guild_id: guild_id.clone(),
            // 自分だけの宿題はチャンネルに通知しない
            channel_id: if personal {
                "0".to_string()
            } else {
                ctx.channel_id().to_string()
            },
            created_by: ctx.author().id.to_string(),
            subject: subject.trim().to_string(),
            title,
            description: memo,
            due_date,
            repeat_id: None,
        })
        .await?;

    let Some(hw) = db.hw_get(id, guild_id).await? else {
        return reply_hw_not_found(ctx, id).await;
    };
    if !created {
        ctx.send(
            poise::CreateReply::default()
                .ephemeral(personal)
                .content(format!(
                    "#{} {} はさっき登録済みなので、新しくは登録しませんでした。",
                    hw.id,
                    hw.label()
                )),
        )
        .await?;
        return Ok(());
    }
    if personal {
        let title = match kind {
            HwKind::Homework => "🔒 自分だけの宿題を登録しました",
            HwKind::Exam => "🔒 自分だけのテストを登録しました",
        };
        let embed =
            hw_embed(&hw, title, Colour(0x5865F2)).footer(serenity::CreateEmbedFooter::new(
                "他の人には見えません。期限前の DM 通知や毎日のまとめの設定は /hw me",
            ));
        let components = match kind {
            HwKind::Homework => done_buttons(std::slice::from_ref(&hw), false, hw_links(ctx, &hw)),
            HwKind::Exam => link_row(hw_links(ctx, &hw)),
        };
        ctx.send(
            poise::CreateReply::default()
                .ephemeral(true)
                .embed(embed)
                .components(components),
        )
        .await?;
        return Ok(());
    }
    // 「登録・期限前の通知でもメンション」の設定なら通知ロールを鳴らす（他のメンションは鳴らさない）
    let settings = db.hw_settings(hw.guild_id.clone()).await?;
    let mention = settings.for_event_mention();
    let mut base = poise::CreateReply::default().allowed_mentions(role_allowed_mentions(mention));
    if mention.is_some_and(|s| s.notify_role_id.is_some()) {
        base = base.content(with_role_mention(
            mention,
            format!("新しい{}が登録されました", hw.kind.display()),
        ));
    }
    let reply = match kind {
        HwKind::Homework => base
            .embed(
                hw_embed(&hw, "📚 宿題を登録しました", Colour(0x2ECC71)).footer(
                    serenity::CreateEmbedFooter::new(
                        "終わったらボタンか /hw done で自分の分を完了にできます",
                    ),
                ),
            )
            .components(done_buttons(
                std::slice::from_ref(&hw),
                false,
                hw_links(ctx, &hw),
            )),
        HwKind::Exam => base
            .embed(hw_embed(&hw, "📝 テストを登録しました", Colour(0xE74C3C)))
            .components(link_row(hw_links(ctx, &hw))),
    };
    ctx.send(reply).await?;
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// /hw todo
// ────────────────────────────────────────────────────────────────────────────

/// 自分がまだ終わっていない宿題（自分だけの分も。DM では入っているサーバーの分もまとめて）
#[poise::command(slash_command)]
pub async fn todo(
    ctx: Context<'_>,
    #[description = "科目で絞り込み"]
    #[autocomplete = "ac_subject"]
    subject: Option<String>,
) -> Result<(), Error> {
    let me = ctx.author().id.to_string();
    // DM では入っているサーバーを確かめるのに時間がかかることがあるので先に応答しておく
    ctx.defer_ephemeral().await?;

    let query = HwQuery {
        kind: Some(HwKind::Homework),
        subject,
        due_from: Some(recent_from()),
        not_done_by: Some(me.clone()),
        ..Default::default()
    };
    let list = my_items(ctx, query).await?;

    if list.is_empty() {
        reply_ephemeral(ctx, "🎉 未完了の宿題はありません！").await?;
        return Ok(());
    }

    let now = local_now().format(DUE_FORMAT).to_string();
    let pages = build_pages(
        "📝 あなたの未完了の宿題",
        Colour(0xE67E22),
        &list,
        |(hw, server)| {
            let (name, value) = hw_field(hw, &me, server.as_deref());
            if hw.due_date < now {
                (format!("⚠️ 期限切れ {}", name), value)
            } else {
                (name, value)
            }
        },
    );
    send_paginated(ctx, pages, true, ctx_web_button(ctx, WebTab::Todo)).await
}

// ────────────────────────────────────────────────────────────────────────────
// /hw list
// ────────────────────────────────────────────────────────────────────────────

/// 宿題の一覧を表示する
#[poise::command(slash_command)]
pub async fn list(
    ctx: Context<'_>,
    #[description = "科目で絞り込み"]
    #[autocomplete = "ac_subject"]
    subject: Option<String>,
    #[description = "期限が過ぎたものを表示する (デフォルト: false)"] past: Option<bool>,
) -> Result<(), Error> {
    show_list(ctx, HwKind::Homework, subject, past.unwrap_or(false)).await
}

async fn show_list(
    ctx: Context<'_>,
    kind: HwKind,
    subject: Option<String>,
    past: bool,
) -> Result<(), Error> {
    // サーバーではそのサーバーの一覧（みんなに見える）、DM などでは自分だけの一覧
    let guild_id = list_space(ctx);
    let personal = personal_owner(&guild_id).is_some();
    let now = local_now().format(DUE_FORMAT).to_string();

    let query = HwQuery {
        kind: Some(kind),
        subject: subject.clone(),
        due_from: (!past).then(|| now.clone()),
        due_until: past.then(|| now.clone()),
        newest_first: past,
        ..Default::default()
    };
    let list = ctx.data().db.hw_list(guild_id, query).await?;

    if list.is_empty() {
        let msg = match (kind, past) {
            (HwKind::Homework, true) => "期限が過ぎた宿題はありません。",
            (HwKind::Homework, false) => "これからの宿題はありません。`/hw add` で登録できます。",
            (HwKind::Exam, true) => "終わったテストはありません。",
            (HwKind::Exam, false) => {
                "これからのテストはありません。`/hw exam add` で登録できます。"
            }
        };
        reply_ephemeral(ctx, msg).await?;
        return Ok(());
    }

    let mut title = match (kind, past) {
        (HwKind::Homework, true) => "🗂️ 期限が過ぎた宿題",
        (HwKind::Homework, false) => "📚 宿題一覧",
        (HwKind::Exam, true) => "🗂️ 終わったテスト",
        (HwKind::Exam, false) => "📝 テストの予定",
    }
    .to_string();
    if personal {
        title = format!("🔒 {}（自分だけ）", title);
    }
    if let Some(s) = &subject {
        title += &format!("（{}）", truncate(s, 30));
    }
    let me = ctx.author().id.to_string();
    let colour = match kind {
        HwKind::Homework => Colour(0x9B59B6),
        HwKind::Exam => Colour(0xE74C3C),
    };
    let pages = build_pages(&title, colour, &list, |hw| hw_field(hw, &me, None));
    send_paginated(
        ctx,
        pages,
        personal,
        ctx_web_button(ctx, WebTab::from(kind)),
    )
    .await
}

// ────────────────────────────────────────────────────────────────────────────
// /hw done, /hw undo
// ────────────────────────────────────────────────────────────────────────────

/// 自分の分の宿題を完了にする
#[poise::command(slash_command)]
pub async fn done(
    ctx: Context<'_>,
    #[description = "宿題（入力すると候補が出ます）"]
    #[autocomplete = "ac_my_todo"]
    id: i64,
) -> Result<(), Error> {
    set_done(ctx, id, true).await
}

/// 自分の分の完了を取り消す
#[poise::command(slash_command)]
pub async fn undo(
    ctx: Context<'_>,
    #[description = "宿題（入力すると候補が出ます）"]
    #[autocomplete = "ac_my_done"]
    id: i64,
) -> Result<(), Error> {
    set_done(ctx, id, false).await
}

async fn set_done(ctx: Context<'_>, id: i64, done: bool) -> Result<(), Error> {
    let db = &ctx.data().db;
    let me = ctx.author().id.to_string();

    let Some(hw) = find_hw(ctx, id).await? else {
        return reply_hw_not_found(ctx, id).await;
    };
    let guild_id = hw.guild_id.clone();
    if hw.kind == HwKind::Exam {
        return reply_ephemeral(ctx, "テストには完了の記録はありません。").await;
    }
    let Some(changed) = db.hw_set_done(id, guild_id.clone(), me, done).await? else {
        return reply_hw_not_found(ctx, id).await;
    };
    let Some(hw) = db.hw_get(id, guild_id).await? else {
        return reply_hw_not_found(ctx, id).await;
    };

    let msg = match (done, changed) {
        (true, true) if hw.owner().is_some() => {
            format!("✅ #{} {} を完了にしました！", hw.id, hw.label())
        }
        (true, true) => format!(
            "✅ #{} {} を完了にしました！（完了 {}人）",
            hw.id,
            hw.label(),
            hw.done_by.len()
        ),
        (true, false) => format!("#{} {} はもう完了になっています。", hw.id, hw.label()),
        (false, true) => format!("↩️ #{} {} を未完了に戻しました。", hw.id, hw.label()),
        (false, false) => format!("#{} {} はまだ完了になっていません。", hw.id, hw.label()),
    };
    reply_ephemeral(ctx, msg).await
}

// ────────────────────────────────────────────────────────────────────────────
// /hw view
// ────────────────────────────────────────────────────────────────────────────

/// 宿題・テストの詳細と完了した人を表示する
#[poise::command(slash_command)]
pub async fn view(
    ctx: Context<'_>,
    #[description = "宿題・テスト（入力すると候補が出ます）"]
    #[autocomplete = "ac_any"]
    id: i64,
) -> Result<(), Error> {
    let Some(hw) = find_hw(ctx, id).await? else {
        return reply_hw_not_found(ctx, id).await;
    };
    let colour = match hw.kind {
        HwKind::Exam => Colour(0xE74C3C),
        HwKind::Homework if hw.is_done_by(&ctx.author().id.to_string()) => Colour(0x2ECC71),
        HwKind::Homework => Colour(0xF1C40F),
    };
    let title = format!("{} {} #{}", hw.kind.emoji(), hw.kind.display(), hw.id);
    let embed = hw_embed(&hw, &title, colour);
    ctx.send(
        poise::CreateReply::default()
            // 自分だけのものは他の人に見せない
            .ephemeral(hw.owner().is_some())
            .embed(embed)
            .components(done_buttons(
                std::slice::from_ref(&hw),
                false,
                hw_links(ctx, &hw),
            )),
    )
    .await?;
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// /hw copy ・ /hw share
// ────────────────────────────────────────────────────────────────────────────

/// 前の宿題・テストを複製して登録する（期限だけ変えれば OK）
#[poise::command(slash_command)]
pub async fn copy(
    ctx: Context<'_>,
    #[description = "複製する宿題・テスト（入力すると候補が出ます）"]
    #[autocomplete = "ac_any"]
    id: i64,
    #[description = "新しい期限・日時（例: 来週の分なら 金曜 / 12/5）"] due: String,
    #[description = "内容を変える（省略時は元と同じ）"]
    #[max_length = 100]
    title: Option<String>,
    #[description = "メモを変える（省略時は元と同じ）"]
    #[max_length = 1000]
    memo: Option<String>,
) -> Result<(), Error> {
    let Some(src) = find_hw(ctx, id).await? else {
        return reply_hw_not_found(ctx, id).await;
    };
    // 自分だけのものは自分だけのまま複製する
    let private = src.owner().is_some();
    register(
        ctx,
        src.kind,
        src.subject,
        title.unwrap_or(src.title),
        due,
        memo.or(src.description),
        private,
    )
    .await
}

#[derive(Debug, Clone, Copy, PartialEq, poise::ChoiceParameter)]
pub enum ShareKind {
    #[name = "宿題とテスト"]
    All,
    #[name = "宿題だけ"]
    Homework,
    #[name = "テストだけ"]
    Exam,
}

/// これからの宿題・テストを、LINE などに貼れるテキストで表示する（自分にだけ表示）
#[poise::command(slash_command)]
pub async fn share(
    ctx: Context<'_>,
    #[description = "載せるもの (デフォルト: 宿題とテスト)"] kind: Option<ShareKind>,
    #[description = "宿題は自分が終わっていないものだけ (デフォルト: false)"] mine: Option<bool>,
    #[description = "科目で絞り込み"]
    #[autocomplete = "ac_subject"]
    subject: Option<String>,
) -> Result<(), Error> {
    let kind = kind.unwrap_or(ShareKind::All);
    let db = &ctx.data().db;
    let base = HwQuery {
        subject,
        due_from: Some(local_now().format(DUE_FORMAT).to_string()),
        ..Default::default()
    };
    // サーバーではそのサーバーの宿題、DM などでは自分だけの分と入っているサーバーの分
    let in_guild = bot_guild(ctx);
    let fetch = |query: HwQuery| async move {
        match in_guild {
            Some(g) => db.hw_list(g.to_string(), query).await,
            None => Ok(my_items(ctx, query)
                .await?
                .into_iter()
                .map(|(hw, _)| hw)
                .collect()),
        }
    };
    let homework = if kind == ShareKind::Exam {
        vec![]
    } else {
        fetch(HwQuery {
            kind: Some(HwKind::Homework),
            not_done_by: mine.unwrap_or(false).then(|| ctx.author().id.to_string()),
            ..base.clone()
        })
        .await?
    };
    let exams = if kind == ShareKind::Homework {
        vec![]
    } else {
        fetch(HwQuery {
            kind: Some(HwKind::Exam),
            ..base
        })
        .await?
    };

    let text = crate::share::share_text(&homework, &exams);
    if text.is_empty() {
        reply_ephemeral(ctx, "これからの宿題・テストはありません。").await?;
        return Ok(());
    }
    // 長押し（PC はドラッグで選択）でコピーできるよう、本文だけにする。
    // 内容に URL があってもカードを出さない設定のときは、Discord に直接応答してフラグを付ける
    // （poise の返信ではメッセージのフラグを指定できない）
    let hide = match in_guild {
        Some(g) => db.hw_settings(g.to_string()).await?.hide_link_previews,
        None => true,
    };
    let components = link_row(ctx_web_button(ctx, WebTab::Todo));
    if hide && let poise::Context::Application(actx) = ctx {
        let mut flags = serenity::InteractionResponseFlags::EPHEMERAL;
        flags |= serenity::InteractionResponseFlags::SUPPRESS_EMBEDS;
        actx.interaction
            .create_response(
                ctx.serenity_context(),
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content(text)
                        .allowed_mentions(CreateAllowedMentions::new())
                        .components(components)
                        .flags(flags),
                ),
            )
            .await?;
        return Ok(());
    }
    ctx.send(
        poise::CreateReply::default()
            .content(text)
            .allowed_mentions(CreateAllowedMentions::new())
            .components(components)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// /hw edit
// ────────────────────────────────────────────────────────────────────────────

/// 宿題・テストを編集する（期限を変えると通知も再設定されます）
#[poise::command(slash_command)]
pub async fn edit(
    ctx: Context<'_>,
    #[description = "宿題・テスト（入力すると候補が出ます）"]
    #[autocomplete = "ac_any"]
    id: i64,
    #[description = "新しい科目"]
    #[autocomplete = "ac_subject"]
    #[max_length = 30]
    subject: Option<String>,
    #[description = "新しい内容"]
    #[max_length = 100]
    title: Option<String>,
    #[description = "新しい期限・日時（例: 明日 / 金曜 / 12/5 13:00）"] due: Option<String>,
    #[description = "新しいメモ"]
    #[max_length = 1000]
    memo: Option<String>,
) -> Result<(), Error> {
    let db = &ctx.data().db;

    if subject.is_none() && title.is_none() && due.is_none() && memo.is_none() {
        reply_ephemeral(ctx, "変更する項目を少なくとも1つ指定してください。").await?;
        return Ok(());
    }
    let Some(found) = find_hw(ctx, id).await? else {
        return reply_hw_not_found(ctx, id).await;
    };
    let guild_id = found.guild_id.clone();
    let due_date = require_valid_due!(ctx, guild_id, due);

    let edit = HwEdit {
        subject: subject.map(|s| s.trim().to_string()),
        title,
        description: memo,
        due_date,
    };
    let Some(hw) = db.hw_edit(id, guild_id, edit).await? else {
        return reply_hw_not_found(ctx, id).await;
    };

    let title = format!("✏️ {} #{} を更新しました", hw.kind.display(), hw.id);
    let embed = hw_embed(&hw, &title, Colour(0x3498DB));
    ctx.send(
        poise::CreateReply::default()
            .ephemeral(hw.owner().is_some())
            .embed(embed),
    )
    .await?;
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// /hw delete
// ────────────────────────────────────────────────────────────────────────────

/// 宿題・テストを削除する（登録した人か、メッセージの管理権限がある人のみ）
#[poise::command(slash_command)]
pub async fn delete(
    ctx: Context<'_>,
    #[description = "宿題・テスト（入力すると候補が出ます）"]
    #[autocomplete = "ac_any"]
    id: i64,
) -> Result<(), Error> {
    let db = &ctx.data().db;

    let Some(hw) = find_hw(ctx, id).await? else {
        return reply_hw_not_found(ctx, id).await;
    };
    let guild_id = hw.guild_id.clone();
    // 自分だけのものは持ち主（find_hw で確認済み）が消せる
    if hw.owner().is_none() && !can_modify(ctx, &hw.created_by).await {
        reply_ephemeral(
            ctx,
            format!(
                "#{} を削除できるのは登録した <@{}> か、メッセージの管理権限がある人だけです。",
                id, hw.created_by
            ),
        )
        .await?;
        return Ok(());
    }

    if db.hw_delete(id, guild_id).await?.is_none() {
        return reply_hw_not_found(ctx, id).await;
    }
    ctx.send(
        poise::CreateReply::default()
            .ephemeral(hw.owner().is_some())
            .content(format!(
                "🗑️ {} #{} {} を削除しました。",
                hw.kind.display(),
                hw.id,
                hw.label()
            )),
    )
    .await?;
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// /hw exam
// ────────────────────────────────────────────────────────────────────────────

/// テスト・小テストの予定（編集・削除は /hw edit・/hw delete）
#[poise::command(slash_command, subcommands("exam_add", "exam_list"))]
pub async fn exam(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// テスト・小テストを登録する（まとめ投稿や通知にも載ります）
#[poise::command(slash_command, rename = "add")]
pub async fn exam_add(
    ctx: Context<'_>,
    #[description = "科目（例: 英語）"]
    #[autocomplete = "ac_subject"]
    #[max_length = 30]
    subject: String,
    #[description = "内容（例: 単語テスト Unit 3）"]
    #[max_length = 100]
    title: String,
    #[description = "日時（例: 明日 / 金曜 10:40 / 12/5）"] date: String,
    #[description = "メモ（範囲・持ち物など）"]
    #[max_length = 1000]
    memo: Option<String>,
    #[description = "自分だけのテストにする（他の人には見えない。DM では常に自分だけ）"]
    private: Option<bool>,
) -> Result<(), Error> {
    register(
        ctx,
        HwKind::Exam,
        subject,
        title,
        date,
        memo,
        private.unwrap_or(false),
    )
    .await
}

/// テストの予定を表示する
#[poise::command(slash_command, rename = "list")]
pub async fn exam_list(
    ctx: Context<'_>,
    #[description = "科目で絞り込み"]
    #[autocomplete = "ac_subject"]
    subject: Option<String>,
    #[description = "終わったテストを表示する (デフォルト: false)"] past: Option<bool>,
) -> Result<(), Error> {
    show_list(ctx, HwKind::Exam, subject, past.unwrap_or(false)).await
}

// ────────────────────────────────────────────────────────────────────────────
// /hw repeat
// ────────────────────────────────────────────────────────────────────────────

/// 毎週出る宿題（次の回を自動で登録します）
#[poise::command(
    slash_command,
    subcommands("repeat_add", "repeat_list", "repeat_delete")
)]
pub async fn repeat(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// 毎週の宿題を登録する（期限が過ぎると翌週の分が自動で登録されます）
#[poise::command(slash_command, rename = "add")]
pub async fn repeat_add(
    ctx: Context<'_>,
    #[description = "科目（例: 英語）"]
    #[autocomplete = "ac_subject"]
    #[max_length = 30]
    subject: String,
    #[description = "内容（例: 単語テストの勉強）"]
    #[max_length = 100]
    title: String,
    #[description = "期限の曜日"] weekday: WeekdayChoice,
    #[description = "期限の時刻（例: 08:30、省略時はサーバーの設定）"] time: Option<String>,
    #[description = "メモ"]
    #[max_length = 1000]
    memo: Option<String>,
    #[description = "自分だけの毎週の宿題にする（他の人には見えない。DM では常に自分だけ）"]
    private: Option<bool>,
) -> Result<(), Error> {
    let guild_id = target_space(ctx, private.unwrap_or(false));
    let personal = personal_owner(&guild_id).is_some();
    let db = &ctx.data().db;

    let time = match time {
        Some(input) => {
            match parse_time(&input) {
                Some(t) => t,
                None => {
                    return reply_ephemeral(
                    ctx,
                    format!("時刻 `{input}` を解釈できませんでした。`08:30` のように指定してください。"),
                )
                .await;
                }
            }
        }
        None => {
            let settings = db.hw_settings(guild_id.clone()).await?;
            parse_time(&settings.default_time).unwrap_or_default()
        }
    };

    let repeat = HwRepeat {
        id: 0,
        guild_id: guild_id.clone(),
        channel_id: if personal {
            "0".to_string()
        } else {
            ctx.channel_id().to_string()
        },
        created_by: ctx.author().id.to_string(),
        subject: subject.trim().to_string(),
        title,
        description: memo,
        weekday: weekday.index(),
        time: time.format("%H:%M").to_string(),
        last_due: None,
    };
    let rid = db.hw_repeat_add(repeat.clone()).await?;

    // 最初の回をすぐに登録する
    let first_due = next_weekly(local_now(), repeat.weekday, time)
        .format(DUE_FORMAT)
        .to_string();
    let first = match db.hw_repeat_generate(rid, first_due).await? {
        Some(id) => db.hw_get(id, guild_id.clone()).await?,
        None => None,
    };

    let repeat = HwRepeat { id: rid, ..repeat };
    let mut embed = CreateEmbed::new()
        .title("🔁 毎週の宿題を登録しました")
        .colour(Colour(0x1ABC9C))
        .field("設定", repeat_label(&repeat), false)
        .footer(serenity::CreateEmbedFooter::new(
            "期限が過ぎると翌週の分が自動で登録されます。止めるときは /hw repeat delete",
        ));
    let mut reply = poise::CreateReply::default();
    if let Some(hw) = &first {
        embed = embed.field(
            "今回の分",
            format!("#{} 期限: {}", hw.id, format_due(Some(&hw.due_date))),
            false,
        );
        reply = reply.components(done_buttons(
            std::slice::from_ref(hw),
            false,
            web_button(
                ctx.data().web_url.as_deref(),
                Some(&guild_id),
                WebTab::Settings,
            ),
        ));
    }
    if personal {
        embed = embed.title("🔒 自分だけの毎週の宿題を登録しました");
    }
    ctx.send(reply.ephemeral(personal).embed(embed)).await?;
    Ok(())
}

/// 毎週の宿題の一覧
#[poise::command(slash_command, rename = "list")]
pub async fn repeat_list(ctx: Context<'_>) -> Result<(), Error> {
    // サーバーではそのサーバーの分、DM などでは自分だけの分
    let guild_id = list_space(ctx);
    let personal = personal_owner(&guild_id).is_some();
    let list = ctx.data().db.hw_repeats(Some(guild_id)).await?;
    if list.is_empty() {
        return reply_ephemeral(
            ctx,
            "毎週の宿題はありません。`/hw repeat add` で登録できます。",
        )
        .await;
    }
    let pages = build_pages("🔁 毎週の宿題", Colour(0x1ABC9C), &list, |r| {
        (
            truncate(&repeat_label(r), 100),
            format!(
                "登録者: <@{}> | メモ: {}",
                r.created_by,
                truncate(r.description.as_deref().unwrap_or("なし"), 200)
            ),
        )
    });
    send_paginated(ctx, pages, personal, ctx_web_button(ctx, WebTab::Settings)).await
}

/// 毎週の宿題を止める（登録済みの宿題は残ります）
#[poise::command(slash_command, rename = "delete")]
pub async fn repeat_delete(
    ctx: Context<'_>,
    #[description = "毎週の宿題（入力すると候補が出ます）"]
    #[autocomplete = "ac_repeat"]
    id: i64,
) -> Result<(), Error> {
    let db = &ctx.data().db;

    // この場所（サーバー）の分か、自分だけの分
    let found = match db.hw_repeat_get(id, list_space(ctx)).await? {
        Some(r) => Some(r),
        None => db.hw_repeat_get(id, my_space(ctx)).await?,
    };
    let Some(r) = found else {
        return reply_ephemeral(ctx, format!("毎週の宿題 #{} が見つかりません。", id)).await;
    };
    let guild_id = r.guild_id.clone();
    let personal = personal_owner(&guild_id).is_some();
    if !personal && !can_modify(ctx, &r.created_by).await {
        return reply_ephemeral(
            ctx,
            format!(
                "止められるのは登録した <@{}> か、メッセージの管理権限がある人だけです。",
                r.created_by
            ),
        )
        .await;
    }
    db.hw_repeat_delete(id, guild_id).await?;
    ctx.send(
        poise::CreateReply::default()
            .ephemeral(personal)
            .content(format!(
                "⏹️ 毎週の宿題 {} を止めました（登録済みの宿題は残ります）。",
                repeat_label(&r)
            )),
    )
    .await?;
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// /hw stats（達成率）
// ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, poise::ChoiceParameter)]
pub enum StatsPeriodChoice {
    #[name = "今週"]
    Week,
    #[name = "今月"]
    Month,
    #[name = "全期間"]
    All,
}

/// 自分の宿題の達成率を表示する
#[poise::command(slash_command)]
pub async fn stats(
    ctx: Context<'_>,
    #[description = "期間 (デフォルト: 今月)"] period: Option<StatsPeriodChoice>,
    #[description = "チャンネルのみんなに見せる (デフォルト: 自分にだけ表示)"] public: Option<bool>,
) -> Result<(), Error> {
    let period = match period.unwrap_or(StatsPeriodChoice::Month) {
        StatsPeriodChoice::Week => StatsPeriod::Week,
        StatsPeriodChoice::Month => StatsPeriod::Month,
        StatsPeriodChoice::All => StatsPeriod::All,
    };
    let now = local_now();
    let (due_from, due_until, label) = period.range(now);
    let query = HwQuery {
        kind: Some(HwKind::Homework),
        due_from,
        due_until,
        ..Default::default()
    };
    let me = ctx.author();
    // サーバーではそのサーバーの宿題（クラス平均つき）、DM などでは自分だけの分と入っているサーバーの分
    let (list, class, scope) = match bot_guild(ctx) {
        Some(g) => {
            let list = ctx.data().db.hw_list(g.to_string(), query).await?;
            let participants = ctx.data().db.hw_participants(g.to_string()).await?;
            let class = stats::class_average(&list, &participants);
            (list, Some(class), "の宿題")
        }
        None => {
            ctx.defer_ephemeral().await?;
            let list: Vec<Homework> = my_items(ctx, query)
                .await?
                .into_iter()
                .map(|(hw, _)| hw)
                .collect();
            (
                list,
                None,
                "の宿題（自分だけの分と、入っているサーバーの分）",
            )
        }
    };
    let s = stats::compute(&list, &me.id.to_string(), now);

    let mut embed = CreateEmbed::new()
        .title(format!("📊 {} さんの達成率", me.display_name()))
        .description(format!("**{label}**{scope}"))
        .colour(Colour(0x1ABC9C));
    if s.overall.total == 0 {
        embed = embed.field("全体", "この期間の宿題はありません", false);
    } else {
        embed = embed
            .field("全体", format!("`{}`", s.overall.bar()), false)
            .field(
                "期限が過ぎた宿題",
                match s.past.total {
                    0 => "まだありません".to_string(),
                    _ => format!(
                        "{}件中 {}件 完了{}",
                        s.past.total,
                        s.past.done,
                        match s.past.total - s.past.done {
                            0 => " 🎉".to_string(),
                            n => format!("（未完了 {n}件）"),
                        }
                    ),
                },
                true,
            )
            .field(
                "これからの宿題",
                match s.upcoming.total {
                    0 => "ありません".to_string(),
                    _ => format!("{}件中 {}件 完了", s.upcoming.total, s.upcoming.done),
                },
                true,
            );
        let subjects: Vec<String> = s
            .by_subject
            .iter()
            .take(15)
            .map(|sc| format!("`{}` {}", sc.count.bar(), truncate(&sc.subject, 20)))
            .collect();
        embed = embed.field("科目別", subjects.join("\n"), false);
        if let Some(avg) = class.and_then(|c| c.average.map(|a| (a, c.participants))) {
            let (avg, participants) = avg;
            embed = embed.field(
                "クラス平均",
                format!("{avg}%（完了を記録したことがある {participants}人の平均）"),
                false,
            );
        }
    }
    embed = embed.footer(serenity::CreateEmbedFooter::new(
        "宿題のみ（テストは含みません）。完了は /hw done やボタンで記録できます",
    ));

    ctx.send(
        poise::CreateReply::default()
            .embed(embed)
            .components(link_row(ctx_web_button(ctx, WebTab::Todo)))
            .ephemeral(!public.unwrap_or(false)),
    )
    .await?;
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// /hw role（課題通知ロール）
// ────────────────────────────────────────────────────────────────────────────

const ROLE_PREFIX: &str = "hwrole:";
const DEFAULT_ROLE_NAME: &str = "課題通知";

/// 「受け取る／やめる」ボタン付きの案内
fn role_panel(role_id: &str) -> poise::CreateReply {
    let embed = CreateEmbed::new()
        .title("🔔 課題通知ロール")
        .colour(Colour(0x5865F2))
        .description(format!(
            "<@&{role_id}> を付けると、宿題・テストの登録、期限前の通知、毎日のまとめで\
             メンションが届きます。\n下のボタンでいつでも付け外しできます。"
        ));
    let buttons = CreateActionRow::Buttons(vec![
        CreateButton::new(format!("{ROLE_PREFIX}on"))
            .style(ButtonStyle::Primary)
            .emoji('🔔')
            .label("通知を受け取る"),
        CreateButton::new(format!("{ROLE_PREFIX}off"))
            .style(ButtonStyle::Secondary)
            .emoji('🔕')
            .label("受け取らない"),
    ]);
    poise::CreateReply::default()
        .embed(embed)
        .components(vec![buttons])
        // 案内でロールの人を鳴らさない
        .allowed_mentions(CreateAllowedMentions::new())
}

/// 課題通知ロール（作成・付け外しボタンの設置・解除）
#[poise::command(slash_command, subcommands("role_setup", "role_remove"))]
pub async fn role(_ctx: Context<'_>) -> Result<(), Error> {
    Ok(())
}

/// 通知ロールを作成（または既存のロールを指定）して、付け外しボタンを投稿する
#[poise::command(
    slash_command,
    rename = "setup",
    required_permissions = "MANAGE_ROLES",
    required_bot_permissions = "MANAGE_ROLES"
)]
pub async fn role_setup(
    ctx: Context<'_>,
    #[description = "使うロール（省略すると「課題通知」ロールを作成）"] role: Option<
        serenity::Role,
    >,
) -> Result<(), Error> {
    let guild_id = require_bot_guild!(ctx);
    let Some(gid) = bot_guild(ctx) else {
        return Ok(());
    };
    let db = &ctx.data().db;

    let (role_id, mentionable, created) = match role {
        Some(role) => {
            if role.id.get() == gid.get() || role.managed {
                return reply_ephemeral(
                    ctx,
                    "@everyone やボット・連携サービスのロールは使えません。別のロールを指定してください。",
                )
                .await;
            }
            (role.id, role.mentionable, false)
        }
        None => {
            // 設定済みのロールがまだあれば使い回す
            let current = db.hw_settings(guild_id.clone()).await?.notify_role_id;
            let roles = gid.roles(ctx.http()).await?;
            match current
                .and_then(|r| r.parse::<u64>().ok())
                .and_then(|r| roles.get(&RoleId::new(r)))
            {
                Some(existing) => (existing.id, existing.mentionable, false),
                None => {
                    let new_role = gid
                        .create_role(
                            ctx.http(),
                            EditRole::new()
                                .name(DEFAULT_ROLE_NAME)
                                .mentionable(true)
                                .colour(0x5865F2)
                                .audit_log_reason("宿題ボットの課題通知ロール"),
                        )
                        .await?;
                    (new_role.id, true, true)
                }
            }
        }
    };

    db.hw_update_settings(
        guild_id,
        HwSettingsPatch {
            notify_role_id: Some(Some(role_id.to_string())),
            ..Default::default()
        },
    )
    .await?;

    let mut note = if created {
        format!(
            "✅ <@&{role_id}> ロールを作成して、毎日のまとめ投稿でメンションするようにしました。"
        )
    } else {
        format!("✅ 毎日のまとめ投稿で <@&{role_id}> をメンションするようにしました。")
    };
    note += "\n登録時・期限前の通知でも鳴らすときは `/hw settings mention:登録・期限前の通知・まとめ投稿`";
    if !mentionable {
        note += "\n⚠️ このロールは「誰でも@mentionを許可」がオフです。オンにするか、ボットに「@everyone、@here、全てのロールにメンション」権限を付けないと通知が届きません。";
    }
    ctx.send(role_panel(&role_id.to_string()).content(note))
        .await?;
    Ok(())
}

/// 通知ロールのメンションをやめる（ロール自体は削除しません）
#[poise::command(
    slash_command,
    rename = "remove",
    required_permissions = "MANAGE_ROLES"
)]
pub async fn role_remove(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = require_bot_guild!(ctx);
    ctx.data()
        .db
        .hw_update_settings(
            guild_id,
            HwSettingsPatch {
                notify_role_id: Some(None),
                ..Default::default()
            },
        )
        .await?;
    ctx.say("🔕 課題の通知でロールをメンションしないようにしました（ロールは残っているので、不要ならサーバー設定から削除してください）。")
        .await?;
    Ok(())
}

/// 「通知を受け取る／受け取らない」ボタン
async fn handle_role_button(
    ctx: &serenity::Context,
    data: &Data,
    interaction: &ComponentInteraction,
    action: &str,
) -> Result<(), Error> {
    let want = match action {
        "on" => true,
        "off" => false,
        _ => return Ok(()),
    };
    let respond = |content: String| {
        CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .ephemeral(true)
                .content(content),
        )
    };
    let (Some(guild_id), Some(member)) = (interaction.guild_id, interaction.member.as_ref()) else {
        return Ok(());
    };
    let role = data
        .db
        .hw_settings(guild_id.to_string())
        .await?
        .notify_role_id
        .and_then(|r| r.parse::<u64>().ok())
        .map(RoleId::new);
    let Some(role) = role else {
        interaction
            .create_response(
                ctx,
                respond(
                    "通知ロールが設定されていません。管理者に `/hw role setup` を頼んでください。"
                        .into(),
                ),
            )
            .await?;
        return Ok(());
    };

    let has = member.roles.contains(&role);
    let content = if has == want {
        if want {
            format!("もう <@&{role}> が付いています。")
        } else {
            format!("<@&{role}> は付いていません。")
        }
    } else {
        let result = if want {
            ctx.http
                .add_member_role(guild_id, member.user.id, role, Some("課題通知を受け取る"))
                .await
        } else {
            ctx.http
                .remove_member_role(
                    guild_id,
                    member.user.id,
                    role,
                    Some("課題通知を受け取らない"),
                )
                .await
        };
        match result {
            Ok(()) if want => format!("🔔 <@&{role}> を付けました。課題の通知が届きます。"),
            Ok(()) => format!("🔕 <@&{role}> を外しました。"),
            Err(e) => {
                eprintln!("通知ロールの付け外しに失敗しました: {e:?}");
                "ロールを変更できませんでした。ボットに「ロールの管理」権限があり、ボットのロールが通知ロールより上にあるか確認してください。".into()
            }
        }
    };
    interaction.create_response(ctx, respond(content)).await?;
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// /hw settings
// ────────────────────────────────────────────────────────────────────────────

fn settings_embed(s: &HwSettings) -> CreateEmbed {
    let channel = s
        .channel_id
        .as_ref()
        .map(|c| format!("<#{c}>"))
        .unwrap_or_else(|| "未設定（宿題を登録したチャンネル）".to_string());
    let summary = match (&s.summary_time, &s.channel_id) {
        (None, _) => "オフ".to_string(),
        (Some(t), Some(_)) => format!("毎日 {t}"),
        (Some(t), None) => format!("毎日 {t}（最後に宿題・タスクを登録したチャンネルへ）"),
    };
    CreateEmbed::new()
        .title("⚙️ 宿題の設定")
        .colour(Colour(0x95A5A6))
        .field("通知チャンネル", channel, false)
        .field("期限前の通知", format_remind(s.remind_before), true)
        .field("まとめ投稿", summary, true)
        .field(
            "通知ロール",
            match &s.notify_role_id {
                None => "なし（/hw role setup で設定）".to_string(),
                Some(r) if s.mention_all => format!("<@&{r}>（登録・期限前の通知・まとめ投稿）"),
                Some(r) => format!("<@&{r}>（まとめ投稿だけ）"),
            },
            true,
        )
        .field(
            "時刻を省略したときの期限（/task も共通）",
            &s.default_time,
            true,
        )
        .field(
            "本文の URL のカード",
            if s.hide_link_previews {
                "出さない"
            } else {
                "出す"
            },
            true,
        )
        .footer(serenity::CreateEmbedFooter::new(format!(
            "時刻は {} / 期限前の通知は 22:00〜7:00 を避けて送ります / 個人の DM 通知は /hw notify で設定",
            timezone()
        )))
}

#[derive(Debug, Clone, Copy, PartialEq, poise::ChoiceParameter)]
pub enum MentionChoice {
    #[name = "まとめ投稿だけ"]
    Summary,
    #[name = "登録・期限前の通知・まとめ投稿"]
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, poise::ChoiceParameter)]
pub enum LinkPreviewChoice {
    #[name = "出さない"]
    Hide,
    #[name = "出す"]
    Show,
}

/// サーバーの宿題の通知・まとめ投稿を設定する（何も指定しないと現在の設定を表示）
#[poise::command(slash_command)]
pub async fn settings(
    ctx: Context<'_>,
    #[description = "通知・まとめ投稿を送るチャンネル"]
    #[channel_types("Text")]
    channel: Option<serenity::GuildChannel>,
    #[description = "期限前にチャンネルへ通知するタイミング"] remind: Option<HwRemindChoice>,
    #[description = "毎日のまとめ投稿の時刻（初期値 21:00、例: 7:30 / オフ）"] summary: Option<
        String,
    >,
    #[description = "期限の時刻を省略したときの時刻（例: 08:30）"] default_time: Option<String>,
    #[description = "通知などの本文に入った URL をカードで表示するか（初期値: 出さない）"]
    link_preview: Option<LinkPreviewChoice>,
    #[description = "通知ロールをメンションするとき（初期値: まとめ投稿だけ）"] mention: Option<
        MentionChoice,
    >,
) -> Result<(), Error> {
    let guild_id = require_bot_guild!(ctx);
    let db = &ctx.data().db;

    let summary_time = match summary.as_deref().map(str::trim) {
        None => None,
        Some("オフ" | "off" | "OFF" | "なし") => Some(None),
        Some(input) => match parse_time(input) {
            Some(t) => Some(Some(t.format("%H:%M").to_string())),
            None => {
                reply_ephemeral(
                    ctx,
                    format!("まとめ投稿の時刻 `{input}` を解釈できませんでした。`21:00` や `オフ` で指定してください。"),
                )
                .await?;
                return Ok(());
            }
        },
    };
    let default_time = match default_time.as_deref() {
        None => None,
        Some(input) => {
            match parse_time(input) {
                Some(t) => Some(t.format("%H:%M").to_string()),
                None => {
                    reply_ephemeral(
                    ctx,
                    format!("時刻 `{input}` を解釈できませんでした。`08:30` のように指定してください。"),
                )
                .await?;
                    return Ok(());
                }
            }
        }
    };

    let mut patch = HwSettingsPatch {
        channel_id: channel.map(|c| Some(c.id.to_string())),
        remind_before: remind.map(|r| r.to_seconds()),
        summary_time,
        default_time,
        notify_role_id: None,
        hide_link_previews: link_preview.map(|c| c == LinkPreviewChoice::Hide),
        mention_all: mention.map(|c| c == MentionChoice::All),
    };

    let changed = patch.channel_id.is_some()
        || patch.remind_before.is_some()
        || patch.summary_time.is_some()
        || patch.default_time.is_some()
        || patch.hide_link_previews.is_some()
        || patch.mention_all.is_some();
    if !changed {
        let current = db.hw_settings(guild_id).await?;
        ctx.send(poise::CreateReply::default().embed(settings_embed(&current)))
            .await?;
        return Ok(());
    }

    // まとめ投稿をオンにしたのに通知チャンネルが未設定なら、このチャンネルを使う
    if matches!(patch.summary_time, Some(Some(_))) && patch.channel_id.is_none() {
        let current = db.hw_settings(guild_id.clone()).await?;
        if current.channel_id.is_none() {
            patch.channel_id = Some(Some(ctx.channel_id().to_string()));
        }
    }

    let updated = db.hw_update_settings(guild_id, patch).await?;
    ctx.send(
        poise::CreateReply::default()
            .content("✅ 設定を更新しました")
            .embed(settings_embed(&updated)),
    )
    .await?;
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────────
// /hw notify
// ────────────────────────────────────────────────────────────────────────────

/// 自分が未完了の宿題とテストを DM で知らせてもらう（自分だけの設定）
#[poise::command(slash_command)]
pub async fn notify(
    ctx: Context<'_>,
    #[description = "期限のどれくらい前に DM するか（オフで停止）"] timing: Option<HwRemindChoice>,
) -> Result<(), Error> {
    let guild_id = require_bot_guild!(ctx);
    let db = &ctx.data().db;
    let me = ctx.author().id.to_string();

    let Some(timing) = timing else {
        let current = db.hw_get_dm(guild_id, me).await?;
        reply_ephemeral(
            ctx,
            format!(
                "🔔 あなたの DM 通知: **{}**\n`/hw notify timing:` で変更できます。",
                format_remind(current)
            ),
        )
        .await?;
        return Ok(());
    };

    let secs = timing.to_seconds();
    db.hw_set_dm(guild_id, me, secs).await?;
    let msg = match secs {
        Some(secs) => format!(
            "🔔 未完了の宿題とテストを **{}** に DM でお知らせします。\n（サーバーメンバーからの DM を許可しておいてください）",
            format_duration(secs)
        ),
        None => "🔕 DM 通知をオフにしました。".to_string(),
    };
    reply_ephemeral(ctx, msg).await
}

// ────────────────────────────────────────────────────────────────────────────
// /hw me（自分の設定）
// ────────────────────────────────────────────────────────────────────────────

fn user_settings_embed(s: &UserSettings) -> CreateEmbed {
    let summary = match &s.summary_time {
        Some(t) => format!(
            "毎日 {t}（自分だけの分と、入っているサーバーのまだ終わっていない宿題・近いテスト。何もない日は送りません）"
        ),
        None => "オフ".to_string(),
    };
    let remind = match s.remind_before {
        Some(secs) => format!("{} に DM", format_duration(secs)),
        None => "オフ".to_string(),
    };
    CreateEmbed::new()
        .title("🙋 自分の設定")
        .colour(Colour(0x5865F2))
        .description("DM で届く通知とまとめの設定です。サーバーのみんなには影響しません。")
        .field("自分だけの宿題・テストの通知", remind, false)
        .field("毎日のまとめ（DM）", summary, false)
        .field("DM を送らない曜日", format_quiet_days(s.quiet_days), false)
        .footer(serenity::CreateEmbedFooter::new(format!(
            "時刻は {} / 22:00〜7:00 と送らない曜日を避けて送ります / サーバーの宿題の DM 通知は、そのサーバーで /hw notify",
            timezone()
        )))
}

/// 自分の設定（DM で届く通知・毎日のまとめ・送らない曜日）。何も指定しないと今の設定を表示
#[poise::command(slash_command)]
pub async fn me(
    ctx: Context<'_>,
    #[description = "自分だけの宿題・テストを DM で知らせるタイミング"] remind: Option<
        HwRemindChoice,
    >,
    #[description = "毎日のまとめを DM で受け取る時刻（例: 7:30 / オフ）"] summary: Option<String>,
    #[description = "DM を送らない曜日（例: 土日 / 平日 / 月,水 / なし）"] quiet: Option<String>,
) -> Result<(), Error> {
    let db = &ctx.data().db;
    let me = ctx.author().id.to_string();

    let summary_time = match summary.as_deref().map(str::trim) {
        None => None,
        Some("オフ" | "off" | "OFF" | "なし") => Some(None),
        Some(input) => match parse_time(input) {
            Some(t) => Some(Some(t.format("%H:%M").to_string())),
            None => {
                return reply_ephemeral(
                    ctx,
                    format!("まとめの時刻 `{input}` を解釈できませんでした。`7:30` や `オフ` で指定してください。"),
                )
                .await;
            }
        },
    };
    let quiet_days = match quiet.as_deref() {
        None => None,
        Some(input) => match parse_quiet_days(input) {
            Some(bits) => Some(bits),
            None => {
                return reply_ephemeral(
                    ctx,
                    format!("曜日 `{input}` を解釈できませんでした。`土日` `平日` `月,水` `なし` のように指定してください。"),
                )
                .await;
            }
        },
    };
    let patch = UserSettingsPatch {
        remind_before: remind.map(|r| r.to_seconds()),
        summary_time,
        quiet_days,
    };
    let changed =
        patch.remind_before.is_some() || patch.summary_time.is_some() || patch.quiet_days.is_some();
    let s = if changed {
        db.user_update_settings(me, patch).await?
    } else {
        db.user_settings(me).await?
    };

    let mut reply = poise::CreateReply::default()
        .ephemeral(true)
        .embed(user_settings_embed(&s))
        .components(link_row(web_button(
            ctx.data().web_url.as_deref(),
            Some(&my_space(ctx)),
            WebTab::Settings,
        )));
    if changed {
        let mut note = "✅ 自分の設定を更新しました".to_string();
        if s.quiet_days & 0x7f == 0x7f {
            note += "\n⚠️ すべての曜日を「送らない」にしたので、DM の通知とまとめは届きません。";
        }
        if s.summary_time.is_some() || s.remind_before.is_some() {
            note += "\n（ボットからの DM を受け取れるようにしておいてください）";
        }
        reply = reply.content(note);
    }
    ctx.send(reply).await?;
    Ok(())
}

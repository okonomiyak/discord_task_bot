//! 「自分のやること」: 自分だけの宿題・テストと、自分が入っているサーバーの宿題・テストをまとめる。
//! DM の /hw todo・毎日のまとめ（DM）・DM での ID 指定に使う

use poise::serenity_prelude::{GuildId, UserId};

use crate::{
    Error,
    db::Database,
    members::Members,
    models::{Homework, HwQuery, personal_owner, personal_space},
};

/// 宿題・テストと、どこのものか（自分だけなら None、サーバーならその名前）
pub type MineItem = (Homework, Option<String>);

/// 自分だけのスペースと、user が入っているサーバーから query に合うものを集めて期限順に並べる
pub async fn collect(
    db: &Database,
    members: &Members,
    user_id: &str,
    query: HwQuery,
) -> Result<Vec<MineItem>, Error> {
    let mut items: Vec<MineItem> = db
        .hw_list(personal_space(user_id), query.clone())
        .await?
        .into_iter()
        .map(|hw| (hw, None))
        .collect();
    if let Ok(uid) = user_id.parse::<u64>()
        && uid > 0
    {
        for (gid, name) in members.guilds_of(UserId::new(uid)).await {
            for hw in db.hw_list(gid, query.clone()).await? {
                items.push((hw, Some(name.clone())));
            }
        }
    }
    sort(&mut items, query.newest_first);
    Ok(items)
}

pub fn sort(items: &mut [MineItem], newest_first: bool) {
    items.sort_by(|(a, _), (b, _)| {
        let order = a.due_date.cmp(&b.due_date).then(a.id.cmp(&b.id));
        if newest_first { order.reverse() } else { order }
    });
}

/// user が見てよい宿題・テストか。
/// 自分だけのものは持ち主だけ、サーバーのものはそのサーバーのメンバーだけ
pub async fn can_see(members: &Members, hw: &Homework, user_id: &str) -> bool {
    if let Some(owner) = personal_owner(&hw.guild_id) {
        return owner == user_id;
    }
    match (hw.guild_id.parse::<u64>(), user_id.parse::<u64>()) {
        (Ok(g), Ok(u)) if g > 0 && u > 0 => {
            members.is_member(GuildId::new(g), UserId::new(u)).await
        }
        _ => false,
    }
}

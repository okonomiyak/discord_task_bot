//! ユーザーが、ボットのいるどのサーバーに入っているか。
//! DM で「自分のやること」やまとめを出すときに、自分だけの宿題とクラスの宿題をいっしょに集めるのに使う

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use poise::serenity_prelude::{self as serenity, Cache, GuildId, Http, StatusCode, UserId};

/// 「入っている／いない」を覚えておく時間
const TTL: Duration = Duration::from_secs(10 * 60);

pub struct Members {
    http: Arc<Http>,
    cache: Arc<Cache>,
    known: Mutex<HashMap<(GuildId, UserId), (bool, Instant)>>,
}

impl std::fmt::Debug for Members {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Members").finish_non_exhaustive()
    }
}

impl Members {
    pub fn new(http: Arc<Http>, cache: Arc<Cache>) -> Self {
        Self {
            http,
            cache,
            known: Mutex::new(HashMap::new()),
        }
    }

    /// ボットがいるサーバーの名前
    pub fn guild_name(&self, guild: GuildId) -> String {
        self.cache
            .guild(guild)
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "サーバー".to_string())
    }

    /// user がそのサーバーのメンバーか（分からないときは false）
    pub async fn is_member(&self, guild: GuildId, user: UserId) -> bool {
        if let Some((known, at)) = self.known.lock().unwrap().get(&(guild, user))
            && at.elapsed() < TTL
        {
            return *known;
        }
        let cached = self
            .cache
            .guild(guild)
            .is_some_and(|g| g.members.contains_key(&user));
        let found = if cached {
            Some(true)
        } else {
            match self.http.get_member(guild, user).await {
                Ok(_) => Some(true),
                Err(serenity::Error::Http(e)) if e.status_code() == Some(StatusCode::NOT_FOUND) => {
                    Some(false)
                }
                Err(e) => {
                    eprintln!("メンバーの確認に失敗しました (guild {guild}, user {user}): {e:?}");
                    None
                }
            }
        };
        if let Some(known) = found {
            self.known
                .lock()
                .unwrap()
                .insert((guild, user), (known, Instant::now()));
        }
        found.unwrap_or(false)
    }

    /// user が入っている、ボットのいるサーバー（ID, 名前）
    pub async fn guilds_of(&self, user: UserId) -> Vec<(String, String)> {
        let mut guilds = vec![];
        for guild in self.cache.guilds() {
            if self.is_member(guild, user).await {
                guilds.push((guild.to_string(), self.guild_name(guild)));
            }
        }
        guilds.sort_by(|a, b| a.1.cmp(&b.1));
        guilds
    }
}

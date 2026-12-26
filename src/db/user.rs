//! 個人の設定（DM で届く通知・まとめ・通知しない曜日）

use rusqlite::{Connection, OptionalExtension, params};

use super::Database;
use crate::models::{UserSettings, UserSettingsPatch};

/// DB 上でオフを表す値（remind_before の NULL は「未設定 = 初期値」）
const OFF: i64 = 0;

pub(super) fn init(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS user_settings (
            user_id           TEXT PRIMARY KEY,
            remind_before     INTEGER,
            summary_time      TEXT,
            quiet_days        INTEGER NOT NULL DEFAULT 0,
            last_summary_date TEXT
        );",
    )
}

const COLUMNS: &str = "user_id, remind_before, summary_time, quiet_days, last_summary_date";

fn row_to_settings(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserSettings> {
    let remind_before: Option<i64> = row.get(1)?;
    Ok(UserSettings {
        user_id: row.get(0)?,
        remind_before: match remind_before {
            None => Some(UserSettings::DEFAULT_REMIND_BEFORE),
            Some(OFF) => None,
            Some(secs) => Some(secs),
        },
        summary_time: row.get(2)?,
        quiet_days: row.get(3)?,
        last_summary_date: row.get(4)?,
    })
}

fn get(conn: &Connection, user_id: &str) -> rusqlite::Result<UserSettings> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM user_settings WHERE user_id = ?1"),
            params![user_id],
            row_to_settings,
        )
        .optional()?
        .unwrap_or_else(|| UserSettings::default_for(user_id.to_string())))
}

fn save(conn: &Connection, s: &UserSettings) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO user_settings (user_id, remind_before, summary_time, quiet_days, last_summary_date)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (user_id) DO UPDATE SET
            remind_before = excluded.remind_before,
            summary_time = excluded.summary_time,
            quiet_days = excluded.quiet_days,
            last_summary_date = excluded.last_summary_date",
        params![
            s.user_id,
            s.remind_before.unwrap_or(OFF),
            s.summary_time,
            s.quiet_days & 0x7f,
            s.last_summary_date
        ],
    )?;
    Ok(())
}

impl Database {
    pub async fn user_settings(&self, user_id: String) -> Result<UserSettings, crate::Error> {
        self.call(move |conn| Ok(get(conn, &user_id)?)).await
    }

    pub async fn user_update_settings(
        &self,
        user_id: String,
        patch: UserSettingsPatch,
    ) -> Result<UserSettings, crate::Error> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let mut s = get(&tx, &user_id)?;
            if let Some(v) = patch.remind_before {
                s.remind_before = v;
            }
            if let Some(v) = patch.summary_time {
                s.summary_time = v;
            }
            if let Some(v) = patch.quiet_days {
                s.quiet_days = v & 0x7f;
            }
            save(&tx, &s)?;
            tx.commit()?;
            Ok(s)
        })
        .await
    }

    /// 毎日のまとめを DM で受け取る人
    pub async fn user_summary_targets(&self) -> Result<Vec<UserSettings>, crate::Error> {
        self.call(|conn| {
            let list = conn
                .prepare(&format!(
                    "SELECT {COLUMNS} FROM user_settings WHERE summary_time IS NOT NULL"
                ))?
                .query_map([], row_to_settings)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(list)
        })
        .await
    }

    pub async fn user_set_last_summary_date(
        &self,
        user_id: String,
        date: Option<String>,
    ) -> Result<(), crate::Error> {
        self.call(move |conn| {
            let mut s = get(conn, &user_id)?;
            s.last_summary_date = date;
            save(conn, &s)?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn user_settings_roundtrip() {
        let db = Database::new(":memory:").unwrap();
        db.init().unwrap();

        // 初期値: 自分だけの宿題は 1日前に DM、まとめはオフ、通知しない曜日なし
        let s = db.user_settings("1".into()).await.unwrap();
        assert_eq!(s, UserSettings::default_for("1".into()));
        assert!(db.user_summary_targets().await.unwrap().is_empty());

        let s = db
            .user_update_settings(
                "1".into(),
                UserSettingsPatch {
                    remind_before: Some(None),
                    summary_time: Some(Some("07:30".into())),
                    quiet_days: Some(0b110_0000),
                },
            )
            .await
            .unwrap();
        assert_eq!(s.remind_before, None);
        assert_eq!(db.user_settings("1".into()).await.unwrap(), s);
        assert_eq!(db.user_summary_targets().await.unwrap(), vec![s.clone()]);

        // 変えなかった項目はそのまま
        db.user_set_last_summary_date("1".into(), Some("2025-10-10".into()))
            .await
            .unwrap();
        let s = db
            .user_update_settings(
                "1".into(),
                UserSettingsPatch {
                    remind_before: Some(Some(3600)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(s.remind_before, Some(3600));
        assert_eq!(s.summary_time.as_deref(), Some("07:30"));
        assert_eq!(s.quiet_days, 0b110_0000);
        assert_eq!(s.last_summary_date.as_deref(), Some("2025-10-10"));

        // 他の人には影響しない
        assert_eq!(
            db.user_settings("2".into()).await.unwrap(),
            UserSettings::default_for("2".into())
        );
    }
}

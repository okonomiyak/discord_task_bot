mod commands;
mod db;
mod gcal;
mod hw_notify;
mod members;
mod mine;
mod models;
mod reminder;
mod share;
mod stats;
mod time;
mod web;

use std::sync::Arc;

use poise::serenity_prelude as serenity;

#[derive(Debug)]
pub struct Data {
    pub db: db::Database,
    /// Web ダッシュボードの URL（WEB_BASE_URL、無効なら None）。「Web で開く」ボタンに使う
    pub web_url: Option<String>,
    /// ユーザーがどのサーバーに入っているか（DM で自分のやることをまとめるのに使う）
    pub members: members::Members,
}

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Context<'a> = poise::Context<'a, Data, Error>;

/// グローバルに登録するコマンド。/task はサーバーだけ、それ以外はサーバー・ボットとの DM でも使え、
/// user_install なら自分のアカウントに追加（ユーザーインストール）してどこでも使える。
/// dm_only は GUILD_ID のサーバーに別に登録しているとき（サーバーでは使えない設定にする）
fn global_commands(
    commands: &[poise::Command<Data, Error>],
    dm_only: bool,
    user_install: bool,
) -> Vec<serenity::CreateCommand> {
    use serenity::{InstallationContext as Install, InteractionContext as Where};
    commands
        .iter()
        .filter_map(|c| {
            let builder = c.create_as_slash_command()?;
            if c.name == "task" {
                return (!dm_only).then(|| {
                    builder
                        .integration_types(vec![Install::Guild])
                        .contexts(vec![Where::Guild])
                });
            }
            let mut installs = vec![Install::Guild];
            let mut wheres = vec![Where::BotDm];
            if user_install {
                installs.push(Install::User);
                wheres.push(Where::PrivateChannel);
            }
            if !dm_only {
                wheres.insert(0, Where::Guild);
            }
            Some(builder.integration_types(installs).contexts(wheres))
        })
        .collect()
}

/// コマンドをグローバルに登録する。アプリで「ユーザーインストール」がオフなどで失敗したら、
/// サーバーとボットとの DM だけで登録し直す
async fn register_global(
    ctx: &serenity::Context,
    commands: &[poise::Command<Data, Error>],
    dm_only: bool,
) -> Result<(), Error> {
    let full = global_commands(commands, dm_only, true);
    if let Err(e) = serenity::Command::set_global_commands(ctx, full).await {
        eprintln!(
            "自分のアカウントに追加して使う設定でのコマンド登録に失敗したので、サーバーとボットとの DM だけで登録します: {e}\n\
             （Discord Developer Portal → Installation → Installation Contexts で User Install をオンにすると使えるようになります）"
        );
        serenity::Command::set_global_commands(ctx, global_commands(commands, dm_only, false))
            .await?;
    }
    Ok(())
}

/// 同じ DB を使うボットが既に動いていないか確認し、ロックを取る。
/// 返したファイルを保持している間ロックが続き、プロセス終了で自動的に解放される
fn acquire_instance_lock(db_path: &str) -> Result<std::fs::File, String> {
    let lock_path = format!("{db_path}.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("ロックファイル {lock_path} を開けませんでした: {e}"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "同じデータベース ({db_path}) を使うボットが既に起動しています。\n\
             二重に動かすとコマンドが2回実行されるため終了します。\n\
             もう一方を止めてから起動してください（例: ps aux | grep discord_task_bot）。"
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(format!(
            "ロックファイル {lock_path} をロックできませんでした: {e}"
        )),
    }
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();

    let token = std::env::var("DISCORD_TOKEN").expect("DISCORD_TOKEN が設定されていません");
    let db_path = std::env::var("DATABASE_URL").unwrap_or_else(|_| "tasks.db".to_string());

    let tz: chrono_tz::Tz = std::env::var("TIMEZONE")
        .unwrap_or_else(|_| "Asia/Tokyo".to_string())
        .parse()
        .expect("TIMEZONE が無効です（例: Asia/Tokyo）");
    time::init_timezone(tz);
    println!("タイムゾーン: {}", tz);

    // 二重起動すると1回のコマンドが2回実行される（宿題が2件登録されるなど）ので防ぐ
    let _instance_lock = match acquire_instance_lock(&db_path) {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };

    let database = db::Database::new(&db_path).expect("データベースのオープンに失敗しました");
    database
        .init()
        .expect("データベーススキーマの初期化に失敗しました");
    let db_for_reminder = database.clone();
    let db_for_web = database.clone();

    // Web ダッシュボード（DISCORD_CLIENT_ID などが設定されているときだけ）
    let web_config = web::WebConfig::from_env();
    let web_url = match &web_config {
        Some(Ok(config)) => Some(config.base_url.clone()),
        _ => None,
    };
    let web_url_for_reminder = web_url.clone();

    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            commands: vec![
                commands::task(),
                commands::hw(),
                commands::web(),
                commands::now(),
                commands::help(),
            ],
            on_error: |err| {
                Box::pin(async move {
                    match err {
                        poise::FrameworkError::Command { error, ctx, .. } => {
                            eprintln!("コマンドエラー: {:?}", error);
                            let _ = ctx
                                .send(
                                    poise::CreateReply::default()
                                        .ephemeral(true)
                                        .content(format!("エラーが発生しました: {}", error)),
                                )
                                .await;
                        }
                        err => {
                            if let Err(e) = poise::builtins::on_error(err).await {
                                eprintln!("エラーハンドリング中のエラー: {:?}", e);
                            }
                        }
                    }
                })
            },
            // どのコマンドがいつ・何回届いたかを追えるようにログに残す
            // （同じ ID が2回出れば二重処理、別の ID なら Discord から2回届いている）
            pre_command: |ctx| {
                Box::pin(async move {
                    println!(
                        "コマンド受信: /{} by {} (interaction {})",
                        ctx.command().qualified_name,
                        ctx.author().id,
                        ctx.id()
                    );
                })
            },
            // 完了ボタンはメッセージが古くても・ボット再起動後でも押せるよう、イベントで受け取る
            event_handler: |ctx, event, _framework, data| {
                Box::pin(async move {
                    if let serenity::FullEvent::InteractionCreate {
                        interaction: serenity::Interaction::Component(component),
                    } = event
                        && let Err(e) = commands::handle_component(ctx, data, component).await
                    {
                        eprintln!("ボタン処理エラー: {:?}", e);
                    }
                    Ok(())
                })
            },
            ..Default::default()
        })
        .setup(|ctx, ready, framework| {
            Box::pin(async move {
                println!("ボットが起動しました: {}", ready.user.name);
                let commands = &framework.options().commands;
                if let Ok(guild_id_str) = std::env::var("GUILD_ID") {
                    let guild_id = guild_id_str
                        .parse::<u64>()
                        .expect("GUILD_ID が無効な数値です");
                    poise::builtins::register_in_guild(
                        ctx,
                        commands,
                        serenity::GuildId::new(guild_id),
                    )
                    .await?;
                    println!("コマンドをギルド {} に登録しました（即時反映）", guild_id);
                    // DM・自分のアカウントに追加して使う分は、グローバルに「サーバー以外」で登録する
                    // （GUILD_ID のサーバーで同じコマンドが二重に出ないように）
                    register_global(ctx, commands, true).await?;
                    println!("DM 用のコマンドをグローバルに登録しました");
                } else {
                    register_global(ctx, commands, false).await?;
                    println!("コマンドをグローバルに登録しました（反映まで最大1時間）");
                }
                Ok(Data {
                    db: database,
                    web_url,
                    members: members::Members::new(ctx.http.clone(), ctx.cache.clone()),
                })
            })
        })
        .build();

    let intents = serenity::GatewayIntents::non_privileged();

    let mut client = serenity::ClientBuilder::new(token, intents)
        .framework(framework)
        .await
        .expect("Discord クライアントの作成に失敗しました");

    // リマインダー・期限切れ通知のバックグラウンドタスク（60秒ごとにチェック）
    tokio::spawn(reminder::run(
        db_for_reminder,
        Arc::clone(&client.http),
        Arc::clone(&client.cache),
        web_url_for_reminder,
    ));

    match web_config {
        Some(Ok(config)) => {
            let state = web::AppState::new(
                db_for_web,
                Arc::clone(&client.http),
                Arc::clone(&client.cache),
                config,
            );
            tokio::spawn(web::serve(state));
        }
        Some(Err(e)) => eprintln!("Web ダッシュボードを起動できません: {e}"),
        None => println!(
            "Web ダッシュボードは無効です（DISCORD_CLIENT_ID・DISCORD_CLIENT_SECRET が未設定）"
        ),
    }

    client.start().await.expect("ボットの起動に失敗しました");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_usable_in_dms_and_user_installs() {
        let commands = vec![
            commands::task(),
            commands::hw(),
            commands::web(),
            commands::now(),
            commands::help(),
        ];
        // (名前, integration_types, contexts)
        let summarize = |list: Vec<serenity::CreateCommand>| -> Vec<(String, String, String)> {
            list.into_iter()
                .map(|c| {
                    let v = serde_json::to_value(c).unwrap();
                    (
                        v["name"].as_str().unwrap().to_string(),
                        v["integration_types"].to_string(),
                        v["contexts"].to_string(),
                    )
                })
                .collect()
        };
        let row = |name: &str, i: &str, c: &str| (name.to_string(), i.to_string(), c.to_string());

        // ふつう: /task はサーバーだけ、ほかはサーバー・DM・ユーザーインストール
        let full = summarize(global_commands(&commands, false, true));
        assert_eq!(full[0], row("task", "[0]", "[0]"));
        assert_eq!(full[1], row("hw", "[0,1]", "[0,1,2]"));
        assert_eq!(full.len(), 5);

        // GUILD_ID のときは、サーバー以外だけ（/task は登録しない）
        let dm_only = summarize(global_commands(&commands, true, true));
        assert_eq!(dm_only[0], row("hw", "[0,1]", "[1,2]"));
        assert_eq!(dm_only.len(), 4);

        // ユーザーインストールが使えないとき
        let no_user = summarize(global_commands(&commands, false, false));
        assert_eq!(no_user[1], row("hw", "[0]", "[0,1]"));
        let no_user_dm = summarize(global_commands(&commands, true, false));
        assert_eq!(no_user_dm[0], row("hw", "[0]", "[1]"));
    }

    #[test]
    fn second_instance_is_rejected() {
        let dir = std::env::temp_dir().join(format!("task_bot_lock_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("tasks.db").to_string_lossy().to_string();

        let first = acquire_instance_lock(&db_path).expect("1つ目は起動できる");
        let err = acquire_instance_lock(&db_path).expect_err("2つ目は拒否される");
        assert!(err.contains("既に起動しています"));

        // 1つ目が終了すれば起動できる
        drop(first);
        assert!(acquire_instance_lock(&db_path).is_ok());

        std::fs::remove_dir_all(&dir).ok();
    }
}

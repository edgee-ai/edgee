//! `edgee launch cursor` — configure Cursor's OpenAI-compatible BYOK provider.
//!
//! Cursor stores this configuration in its VS Code-style `state.vscdb`, not in
//! `settings.json`. We snapshot the relevant rows before the first write so
//! `edgee relay cursor` can restore the user's previous provider and use their
//! Cursor plan through the relay.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use console::style;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{preview, util};

const APPLICATION_USER_KEY: &str =
    "src.vs.platform.reactivestorage.browser.reactiveStorageServiceImpl.persistentStorage.applicationUser";
const OPENAI_KEY: &str = "cursorAuth/openAIKey";
const OPENAI_SECRET_KEY: &str = "secret://cursorAuth/openAIKey";

#[derive(Debug, clap::Parser)]
pub struct Options {}

#[derive(Debug, Serialize, Deserialize)]
struct Backup {
    db_path: PathBuf,
    application_user: Option<String>,
    openai_key: Option<String>,
    openai_secret_key: Option<String>,
}

pub async fn run(_opts: Options) -> Result<()> {
    if !preview::enabled() {
        ensure_cursor_stopped()?;
    } else if cursor_is_running() {
        preview::note("Cursor is running: a real launch stops here until you quit it.");
    }

    let mut creds = crate::config::read()?;
    if creds.user_token.as_deref().unwrap_or("").is_empty() {
        crate::commands::auth::login::perform_login().await?;
    }
    crate::commands::auth::login::ensure_org_selected().await?;

    let reprovisioned = crate::commands::auth::login::ensure_valid_provider_key("cursor")
        .await?
        .created;
    if reprovisioned {
        crate::commands::auth::login::ensure_onboarded("cursor").await?;
    }
    creds = crate::config::read()?;

    let api_key = creds
        .provider_api_key("cursor")
        .context("no Edgee API key for 'cursor'; run `edgee auth login`")?;
    let gateway_url = super::resolve_gateway_base_url(&creds).await;
    let (models, catalog) = tokio::join!(
        util::fetch_gateway_models(&gateway_url, api_key),
        util::fetch_model_catalog(&creds)
    );
    let models = util::without_app_subscription_models(models, &catalog);

    let db_path = cursor_state_db_path()?;
    if preview::enabled() {
        if creds.cursor.is_some() {
            preview::note("The profile's Cursor connection mode is set to \"api\".");
        }
        return preview_provider(&db_path, &gateway_url, api_key, &models, &catalog);
    }
    configure_provider(&db_path, &gateway_url, api_key, &models, &catalog)?;
    if let Some(cursor) = creds.cursor.as_mut() {
        cursor.connection = Some("api".into());
        crate::config::write(&creds)?;
    }

    println!(
        "  {} {}",
        style("Cursor configured for Edgee:").green().bold(),
        style(format!("{}/v1", gateway_url.trim_end_matches('/'))).dim()
    );
    println!(
        "  {}",
        style("Use `edgee relay cursor` to switch back to your Cursor plan.").dim()
    );

    // Provider settings persist in Cursor's database, so this launcher can
    // hand off immediately. Only `edgee relay cursor` needs `--wait` to keep
    // its foreground proxy alive for the editor session.
    let status = cursor_command().status().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!(
                "Cursor is not on PATH. In Cursor, run: Command Palette → Install 'cursor' command"
            )
        } else {
            anyhow::anyhow!(e)
        }
    })?;

    if status.code().is_some_and(|code| code != 0) {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

fn cursor_command() -> Command {
    Command::new(util::resolve_binary("cursor"))
}

/// `edgee print-config`: what [`configure_provider`] would write, read from the
/// current database without changing it, then the command that opens Cursor.
fn preview_provider(
    db_path: &Path,
    gateway_url: &str,
    api_key: &str,
    models: &[String],
    catalog: &util::ModelCatalog,
) -> Result<()> {
    if !db_path.is_file() {
        anyhow::bail!(
            "Cursor settings database not found at {}. Open Cursor once, quit it, then retry.",
            db_path.display()
        );
    }
    // `immutable` takes no lock and leaves the `-shm`/`-wal` files alone; a
    // plain read-only open still writes to them.
    let uri = reqwest::Url::from_file_path(db_path)
        .map_err(|()| anyhow::anyhow!("invalid Cursor settings path {}", db_path.display()))?;
    let connection = Connection::open_with_flags(
        format!("{uri}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening Cursor settings at {}", db_path.display()))?;
    let application_user: Option<String> = connection
        .query_row(
            "SELECT value FROM ItemTable WHERE key = ?1",
            [APPLICATION_USER_KEY],
            |row| row.get(0),
        )
        .optional()?;
    drop(connection);

    let blob = provider_blob(application_user.as_deref(), gateway_url, models, catalog)?;
    preview::write_file(db_path, preview_rows(&blob, api_key, models, catalog)?)?;

    let backup_file = backup_path();
    if !backup_file.exists() {
        preview::note(format!(
            "Before the first change, the previous Cursor provider rows are saved to {} so `edgee relay cursor` can restore them.",
            backup_file.display()
        ));
    }
    preview::note("Cursor's settings database is edited in place: only the fields shown change, everything else in it is kept.");
    preview::emit(&cursor_command())
}

/// The rows [`configure_provider`] writes, for the printout. The application
/// settings value is large and holds Cursor's own credentials, so only what
/// Edgee changes in it is shown, model lists condensed.
fn preview_rows(
    blob: &Value,
    api_key: &str,
    models: &[String],
    catalog: &util::ModelCatalog,
) -> Result<String> {
    use std::fmt::Write as _;

    let mut fields = serde_json::Map::new();
    for key in ["openAIBaseUrl", "useOpenAIKey"] {
        if let Some(value) = blob.get(key) {
            fields.insert(key.into(), value.clone());
        }
    }
    let mut out = format!(
        "ItemTable \"{APPLICATION_USER_KEY}\" (JSON; only these changes, the rest is kept):\n{}\n",
        serde_json::to_string_pretty(&Value::Object(fields))?
    );

    let _ = writeln!(
        out,
        "aiSettings.userAddedModels and aiSettings.modelOverrideEnabled: add each of these {} models that is not listed yet:",
        models.len()
    );
    wrap_list(&mut out, models.iter().map(String::as_str));

    let reasoning: Vec<(&str, &[String])> = models
        .iter()
        .filter_map(|id| {
            catalog
                .get(id)
                .map(|metadata| metadata.reasoning_efforts.as_slice())
                .filter(|efforts| !efforts.is_empty())
                .map(|efforts| (id.as_str(), efforts))
        })
        .collect();
    if !reasoning.is_empty() {
        let _ = writeln!(
            out,
            "availableDefaultModels2: picker entry (created if missing) with a \"Reasoning\" parameter and one variant per effort, for {} models:",
            reasoning.len()
        );
        for (id, efforts) in reasoning {
            let _ = writeln!(out, "  {id}: {}", efforts.join(", "));
        }
    }

    let _ = write!(
        out,
        "\nItemTable \"{OPENAI_KEY}\":\n{api_key}\n\nItemTable \"{OPENAI_SECRET_KEY}\": deleted, so Cursor imports and encrypts the key above at startup.\n"
    );
    Ok(out)
}

/// Comma-separated, wrapped at about 100 columns, indented by two.
fn wrap_list<'a>(out: &mut String, items: impl Iterator<Item = &'a str>) {
    let mut line = String::new();
    for item in items {
        if !line.is_empty() && line.len() + item.len() + 2 > 100 {
            out.push_str(&format!("  {line},\n"));
            line.clear();
        }
        if !line.is_empty() {
            line.push_str(", ");
        }
        line.push_str(item);
    }
    if !line.is_empty() {
        out.push_str(&format!("  {line}\n"));
    }
}

/// Restore provider state saved by [`run`] before starting the Plan relay.
pub(crate) fn restore_for_plan() -> Result<()> {
    let path = backup_path();
    if !path.exists() {
        set_connection_mode("plan")?;
        return Ok(());
    }
    ensure_cursor_stopped()?;

    let body = std::fs::read_to_string(&path)
        .with_context(|| format!("reading Cursor provider backup at {}", path.display()))?;
    let backup: Backup = serde_json::from_str(&body).context("parsing Cursor provider backup")?;
    restore_backup(&backup)?;
    std::fs::remove_file(&path)
        .with_context(|| format!("removing Cursor provider backup at {}", path.display()))?;
    set_connection_mode("plan")?;
    eprintln!("{}", style("Restored Cursor plan settings.").dim());
    Ok(())
}

fn set_connection_mode(mode: &str) -> Result<()> {
    let mut creds = crate::config::read()?;
    if let Some(cursor) = creds.cursor.as_mut() {
        cursor.connection = Some(mode.into());
        crate::config::write(&creds)?;
    }
    Ok(())
}

fn configure_provider(
    db_path: &Path,
    gateway_url: &str,
    api_key: &str,
    models: &[String],
    catalog: &util::ModelCatalog,
) -> Result<()> {
    if !db_path.is_file() {
        anyhow::bail!(
            "Cursor settings database not found at {}. Open Cursor once, quit it, then retry.",
            db_path.display()
        );
    }

    let mut connection = Connection::open(db_path)
        .with_context(|| format!("opening Cursor settings at {}", db_path.display()))?;
    let transaction = connection.transaction()?;

    let application_user = read_value(&transaction, APPLICATION_USER_KEY)?;
    let openai_key = read_value(&transaction, OPENAI_KEY)?;
    let openai_secret_key = read_value(&transaction, OPENAI_SECRET_KEY)?;

    let backup_file = backup_path();
    if !backup_file.exists() {
        write_backup(
            &backup_file,
            &Backup {
                db_path: db_path.to_path_buf(),
                application_user: application_user.clone(),
                openai_key,
                openai_secret_key,
            },
        )?;
    }

    let blob = provider_blob(application_user.as_deref(), gateway_url, models, catalog)?;

    set_value(
        &transaction,
        APPLICATION_USER_KEY,
        &serde_json::to_string(&blob)?,
    )?;
    // Modern Cursor prefers the encrypted secret row. Removing it makes Cursor
    // import this legacy cell at startup, encrypt it with Electron safeStorage,
    // then delete the plaintext fallback itself.
    transaction.execute("DELETE FROM ItemTable WHERE key = ?1", [OPENAI_SECRET_KEY])?;
    set_value(&transaction, OPENAI_KEY, api_key)?;
    transaction.commit()?;
    Ok(())
}

/// The application settings value with Edgee configured as the provider.
fn provider_blob(
    application_user: Option<&str>,
    gateway_url: &str,
    models: &[String],
    catalog: &util::ModelCatalog,
) -> Result<Value> {
    let mut blob = application_user
        .map(serde_json::from_str)
        .transpose()
        .context("parsing Cursor application settings")?
        .unwrap_or_else(|| serde_json::json!({}));
    configure_blob(
        &mut blob,
        &format!("{}/v1", gateway_url.trim_end_matches('/')),
        models,
        catalog,
    );
    Ok(blob)
}

fn configure_blob(
    blob: &mut Value,
    base_url: &str,
    models: &[String],
    catalog: &util::ModelCatalog,
) {
    if !blob.is_object() {
        *blob = serde_json::json!({});
    }
    let Some(root) = blob.as_object_mut() else {
        return;
    };
    root.insert("openAIBaseUrl".into(), Value::String(base_url.into()));
    root.insert("useOpenAIKey".into(), Value::Bool(true));

    let ai = root
        .entry("aiSettings")
        .or_insert_with(|| serde_json::json!({}));
    if !ai.is_object() {
        *ai = serde_json::json!({});
    }
    let Some(ai) = ai.as_object_mut() else {
        return;
    };
    merge_models(ai, "userAddedModels", models);
    merge_models(ai, "modelOverrideEnabled", models);
    merge_model_metadata(root, models, catalog);
}

/// Cursor stores model capabilities in `availableDefaultModels2`. Reasoning is
/// one parameter definition per model, whose enum values are the supported
/// efforts; variants bind each picker choice to the corresponding request
/// parameter. Keep one model row rather than encoding efforts into model ids.
fn merge_model_metadata(
    root: &mut serde_json::Map<String, Value>,
    models: &[String],
    catalog: &util::ModelCatalog,
) {
    let available = root
        .entry("availableDefaultModels2")
        .or_insert_with(|| Value::Array(Vec::new()));
    if !available.is_array() {
        *available = Value::Array(Vec::new());
    }
    let Some(available) = available.as_array_mut() else {
        return;
    };

    for id in models {
        let Some(efforts) = catalog
            .get(id)
            .map(|metadata| metadata.reasoning_efforts.as_slice())
            .filter(|efforts| !efforts.is_empty())
        else {
            continue;
        };

        let index = available
            .iter()
            .position(|model| model.get("name").and_then(Value::as_str) == Some(id))
            .unwrap_or_else(|| {
                available.push(cursor_model(id));
                available.len() - 1
            });
        let Some(model) = available[index].as_object_mut() else {
            continue;
        };

        model.insert("supportsThinking".into(), Value::Bool(true));
        model.insert(
            "parameterDefinitions".into(),
            serde_json::json!([{
                "id": "reasoning",
                "name": "Reasoning",
                "markdownTooltip": "Controls how much reasoning effort the model uses.",
                "parameterType": {
                    "enumParameter": {
                        "values": efforts
                            .iter()
                            .map(|effort| serde_json::json!({
                                "value": effort,
                                "displayName": reasoning_effort_label(effort),
                                "modelPickerBadges": []
                            }))
                            .collect::<Vec<_>>()
                    }
                },
                "isCycleableByHotkey": true
            }]),
        );
        model.insert(
            "variants".into(),
            Value::Array(
                efforts
                    .iter()
                    .enumerate()
                    .map(|(index, effort)| {
                        let display_name =
                            format!("{id} {}", reasoning_effort_label(effort));
                        serde_json::json!({
                            "parameterValues": [{
                                "id": "reasoning",
                                "value": effort
                            }],
                            "displayName": display_name,
                            "displayNameOutsidePicker": display_name,
                            "isMaxMode": false,
                            "isDefaultMaxConfig": index == 0,
                            "isDefaultNonMaxConfig": index == 0
                        })
                    })
                    .collect(),
            ),
        );
    }
}

fn cursor_model(id: &str) -> Value {
    serde_json::json!({
        "name": id,
        "defaultOn": false,
        "supportsAgent": true,
        "supportsThinking": true,
        "supportsMaxMode": true,
        "supportsNonMaxMode": true,
        "serverModelName": id,
        "supportsPlanMode": true,
        "supportsSandboxing": true,
        "isUserAdded": true,
        "inputboxShortModelName": id,
        "parameterDefinitions": [],
        "variants": [],
        "legacySlugs": [],
        "idAliases": [],
        "namedModelSectionIndex": 1,
        "cloudAgentEffortModes": [],
        "modelPickerBadges": []
    })
}

fn reasoning_effort_label(effort: &str) -> &str {
    match effort {
        "none" => "None",
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra High",
        "max" => "Max",
        other => other,
    }
}

fn merge_models(ai: &mut serde_json::Map<String, Value>, key: &str, models: &[String]) {
    let list = ai.entry(key).or_insert_with(|| Value::Array(Vec::new()));
    if !list.is_array() {
        *list = Value::Array(Vec::new());
    }
    let Some(list) = list.as_array_mut() else {
        return;
    };
    for model in models {
        if !list.iter().any(|existing| existing.as_str() == Some(model)) {
            list.push(Value::String(model.clone()));
        }
    }
}

fn restore_backup(backup: &Backup) -> Result<()> {
    let mut connection = Connection::open(&backup.db_path)
        .with_context(|| format!("opening Cursor settings at {}", backup.db_path.display()))?;
    let transaction = connection.transaction()?;
    restore_value(
        &transaction,
        APPLICATION_USER_KEY,
        backup.application_user.as_deref(),
    )?;
    restore_value(&transaction, OPENAI_KEY, backup.openai_key.as_deref())?;
    restore_value(
        &transaction,
        OPENAI_SECRET_KEY,
        backup.openai_secret_key.as_deref(),
    )?;
    transaction.commit()?;
    Ok(())
}

fn read_value(transaction: &Transaction<'_>, key: &str) -> Result<Option<String>> {
    transaction
        .query_row("SELECT value FROM ItemTable WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()
        .map_err(Into::into)
}

fn set_value(transaction: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
    transaction.execute(
        "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?1, ?2)",
        (key, value),
    )?;
    Ok(())
}

fn restore_value(transaction: &Transaction<'_>, key: &str, value: Option<&str>) -> Result<()> {
    match value {
        Some(value) => set_value(transaction, key, value),
        None => {
            transaction.execute("DELETE FROM ItemTable WHERE key = ?1", [key])?;
            Ok(())
        }
    }
}

fn write_backup(path: &Path, backup: &Backup) -> Result<()> {
    let parent = path.parent().context("Cursor backup path has no parent")?;
    std::fs::create_dir_all(parent)?;
    let body = serde_json::to_string(backup)?;
    std::fs::write(path, body)
        .with_context(|| format!("writing Cursor provider backup at {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn backup_path() -> PathBuf {
    crate::config::global_data_dir()
        .join("cursor")
        .join("provider-backup.json")
}

fn cursor_state_db_path() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        home_dir().map(|home| {
            home.join("Library/Application Support/Cursor/User/globalStorage/state.vscdb")
        })
    }
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|dir| dir.join("Cursor/User/globalStorage/state.vscdb"))
            .context("APPDATA is not set")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home_dir().ok().map(|home| home.join(".config")))
            .context("HOME and XDG_CONFIG_HOME are not set")?;
        Ok(config.join("Cursor/User/globalStorage/state.vscdb"))
    }
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn ensure_cursor_stopped() -> Result<()> {
    if cursor_is_running() {
        anyhow::bail!(
            "Cursor is running. Quit it completely, then rerun this command so its in-memory settings do not overwrite the provider change."
        );
    }
    Ok(())
}

#[cfg(unix)]
fn cursor_is_running() -> bool {
    let Ok(output) = Command::new("ps").args(["-ax", "-o", "command="]).output() else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        if line.contains(" --type=") {
            return false;
        }
        #[cfg(target_os = "macos")]
        {
            line.contains("Cursor.app/Contents/MacOS/Cursor")
        }
        #[cfg(not(target_os = "macos"))]
        {
            line.split_whitespace()
                .next()
                .and_then(|path| Path::new(path).file_name())
                .is_some_and(|name| name == "cursor")
        }
    })
}

#[cfg(windows)]
fn cursor_is_running() -> bool {
    Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq Cursor.exe", "/NH"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).contains("Cursor.exe"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_blob_preserves_settings_and_merges_models() {
        let mut blob = serde_json::json!({
            "theme": "dark",
            "aiSettings": {
                "userAddedModels": ["mine"],
                "modelOverrideEnabled": ["mine"]
            }
        });
        configure_blob(
            &mut blob,
            "https://api.edgee.ai/v1",
            &["anthropic/claude-sonnet-5".into(), "mine".into()],
            &util::ModelCatalog::new(),
        );

        assert_eq!(blob["theme"], "dark");
        assert_eq!(blob["openAIBaseUrl"], "https://api.edgee.ai/v1");
        assert_eq!(blob["useOpenAIKey"], true);
        assert_eq!(
            blob["aiSettings"]["userAddedModels"],
            serde_json::json!(["mine", "anthropic/claude-sonnet-5"])
        );
    }

    #[test]
    fn provider_blob_adds_reasoning_efforts_to_each_model() {
        let catalog: util::ModelCatalog = [(
            "anthropic/claude-opus-5".to_string(),
            util::ModelMetadata {
                reasoning_efforts: vec!["low".into(), "high".into()],
                ..Default::default()
            },
        )]
        .into();
        let models = vec![
            "anthropic/claude-opus-5".into(),
            "openai/gpt-4.1".into(),
        ];
        let mut blob = serde_json::json!({
            "availableDefaultModels2": [{
                "name": "anthropic/claude-opus-5",
                "tagline": "preserved"
            }]
        });

        configure_blob(
            &mut blob,
            "https://api.edgee.ai/v1",
            &models,
            &catalog,
        );

        assert_eq!(
            blob["aiSettings"]["userAddedModels"],
            serde_json::json!([
                "anthropic/claude-opus-5",
                "openai/gpt-4.1"
            ])
        );
        let model = &blob["availableDefaultModels2"][0];
        assert_eq!(model["tagline"], "preserved");
        assert_eq!(model["supportsThinking"], true);
        assert_eq!(
            model["parameterDefinitions"][0]["parameterType"]["enumParameter"]["values"],
            serde_json::json!([
                {
                    "value": "low",
                    "displayName": "Low",
                    "modelPickerBadges": []
                },
                {
                    "value": "high",
                    "displayName": "High",
                    "modelPickerBadges": []
                }
            ])
        );
        assert_eq!(
            model["variants"][1]["parameterValues"],
            serde_json::json!([{
                "id": "reasoning",
                "value": "high"
            }])
        );
    }

    #[test]
    fn preview_rows_show_edgee_fields_only() {
        let blob = provider_blob(
            Some(r#"{"cursorCreds":{"token":"cursor-secret"},"availableDefaultModels2":[{"name":"cursor-own"}]}"#),
            "https://api.edgee.ai/",
            &["openai/gpt-4.1".into()],
            &util::ModelCatalog::new(),
        )
        .unwrap();
        let catalog: util::ModelCatalog = [(
            "openai/gpt-4.1".to_string(),
            util::ModelMetadata {
                reasoning_efforts: vec!["low".into(), "high".into()],
                ..Default::default()
            },
        )]
        .into();
        let rows =
            preview_rows(&blob, "sk-edgee-key", &["openai/gpt-4.1".into()], &catalog).unwrap();

        assert!(rows.contains(r#""openAIBaseUrl": "https://api.edgee.ai/v1""#));
        assert!(
            rows.contains("add each of these 1 models that is not listed yet:\n  openai/gpt-4.1\n")
        );
        assert!(rows.contains("for 1 models:\n  openai/gpt-4.1: low, high\n"));
        assert!(rows.contains("sk-edgee-key"));
        assert!(rows.contains(&format!("{OPENAI_SECRET_KEY}\": deleted")));
        assert!(!rows.contains("cursor-secret"));
        assert!(!rows.contains("cursor-own"));
    }

    #[test]
    fn wrap_list_breaks_long_lists() {
        let ids: Vec<String> = (0..30).map(|i| format!("vendor/model-{i:02}")).collect();
        let mut out = String::new();
        wrap_list(&mut out, ids.iter().map(String::as_str));
        assert!(out.lines().count() > 1);
        assert!(out
            .lines()
            .all(|line| line.len() <= 103 && line.starts_with("  ")));
        assert_eq!(out.matches("vendor/model-").count(), 30);
    }

    #[test]
    fn provider_state_round_trips_through_backup() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.vscdb");
        let connection = Connection::open(&db_path).unwrap();
        connection
            .execute(
                "CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
                (APPLICATION_USER_KEY, r#"{"openAIBaseUrl":"https://old.example/v1"}"#),
            )
            .unwrap();
        drop(connection);

        let backup = Backup {
            db_path: db_path.clone(),
            application_user: Some(r#"{"openAIBaseUrl":"https://old.example/v1"}"#.into()),
            openai_key: None,
            openai_secret_key: Some("encrypted-old-key".into()),
        };
        restore_backup(&backup).unwrap();

        let connection = Connection::open(db_path).unwrap();
        assert_eq!(
            connection
                .query_row(
                    "SELECT value FROM ItemTable WHERE key = ?1",
                    [OPENAI_SECRET_KEY],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "encrypted-old-key"
        );
    }
}

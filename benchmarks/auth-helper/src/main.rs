//! Read Medha's selected model using its real configuration/credential code.
//! `describe` is secret-free. `snapshot DIR` exports only the selected connection
//! into an owner-only temporary directory supplied by the benchmark adapter.
use anyhow::{Context, Result, ensure};
use runtime::config;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};

fn private_write(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    ensure!(
        matches!(
            args.first().map(String::as_str),
            Some("describe" | "snapshot")
        ),
        "usage: medha-bench-auth describe | snapshot <private-directory>"
    );
    let cfg = config::load()?.context("No Medha model is configured; select one in Medha first")?;
    let selected = cfg
        .startup_model()
        .context("Select a default model in Medha first")?;
    let provider = cfg
        .model_profile(selected)
        .context("Selected profile is missing")?;
    let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(provider)?));
    let metadata = json!({
        "profile": selected, "profile_sha256": hash,
        "model_id": provider.model, "base_url": provider.base_url,
        "provider_id": provider.provider_id, "protocol": provider.protocol.as_str(),
        "auth": provider.auth, "max_context_tokens": provider.max_ctx,
        "max_output_tokens": provider.max_output_tokens,
    });
    if args[0] == "describe" {
        println!("{metadata}");
        return Ok(());
    }
    let destination = Path::new(
        args.get(1)
            .context("snapshot requires a private directory")?,
    );
    ensure!(
        destination.is_dir(),
        "snapshot directory must already exist"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            std::fs::metadata(destination)?.permissions().mode() & 0o077 == 0,
            "snapshot directory must be owner-only (0700)"
        );
    }
    let mut minimal = config::Config::default();
    minimal.models.insert(selected.to_owned(), provider.clone());
    minimal.default_model = Some(selected.to_owned());
    minimal.updates.check = false;
    // No fallback model, old chats, user memories, MCP servers or auxiliary model.
    let mut keys = BTreeMap::<String, String>::new();
    let mut environment = BTreeMap::<String, String>::new();
    if provider.auth == providers::AuthKind::ChatGptPlan {
        let active = cfg
            .chatgpt
            .active
            .as_deref()
            .context("Sign in to ChatGPT in Medha first")?;
        let _ = runtime::chatgpt_accounts::Accounts::openai()
            .access_token(active)
            .await?;
        let id = format!("chatgpt://{active}");
        let saved = config::load_key(&id).context("Selected ChatGPT account has no saved token")?;
        let mut saved: serde_json::Value = serde_json::from_str(&saved)?;
        // Export an access token only. A trial cannot rotate the host's refresh token.
        // Expiration remains real; expiry is an authentication failure, never a model swap.
        saved["refresh_token"] = json!("");
        saved["id_token"] = json!("");
        keys.insert(id, serde_json::to_string(&saved)?);
        minimal.chatgpt = cfg.chatgpt.clone();
        minimal
            .chatgpt
            .accounts
            .retain(|account| account.client_id == active);
    } else if provider.auth.requires_credential() {
        let resolved = config::resolve_model(&cfg, selected)?;
        environment.insert("MEDHA_API_KEY".to_owned(), resolved.credential.clone());
        keys.insert(provider.credential_target().to_owned(), resolved.credential);
    }
    private_write(
        &destination.join("config.toml"),
        toml::to_string(&minimal)?.as_bytes(),
    )?;
    private_write(
        &destination.join("credentials.toml"),
        toml::to_string(&json!({"store":"file", "keys":keys}))?.as_bytes(),
    )?;
    private_write(
        &destination.join("model.json"),
        serde_json::to_vec(&metadata)?.as_slice(),
    )?;
    private_write(
        &destination.join("env.json"),
        serde_json::to_vec(&environment)?.as_slice(),
    )?;
    // Only secret-free metadata goes through stdout or into a run manifest.
    println!("{metadata}");
    Ok(())
}

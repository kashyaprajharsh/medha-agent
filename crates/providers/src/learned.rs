//! What a server showed about a model, kept between sessions: a deployment can
//! differ from the catalogue (a vision model served with images turned off).

use kernel::ImageSupport;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// A deployment can be reconfigured, so an answer is asked for again after this.
const TRUSTED_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    /// Model identity → whether it takes images, and when that was seen.
    #[serde(default)]
    images: HashMap<String, (bool, u64)>,
    /// Model identity → which thinking fields its server refused (`reasoning_content`, `reasoning`), and when.
    #[serde(default)]
    thinking_fields_refused: HashMap<String, (bool, bool, u64)>,
}

#[derive(Default)]
pub(crate) struct Learned {
    path: Option<PathBuf>,
    seen: Mutex<Stored>,
}

impl Learned {
    /// Remember in `path`, starting from what it already holds.
    pub(crate) fn at(path: PathBuf) -> Self {
        let seen = read(&path);
        Self {
            path: Some(path),
            seen: Mutex::new(seen),
        }
    }

    pub(crate) fn images(&self, identity: &str) -> Option<ImageSupport> {
        let seen = self.seen.lock().ok()?;
        let (takes, at) = *seen.images.get(identity)?;
        (now().saturating_sub(at) < TRUSTED_FOR.as_secs()).then_some(if takes {
            ImageSupport::Supported
        } else {
            ImageSupport::Unsupported
        })
    }

    pub(crate) fn thinking_refused(&self, identity: &str) -> kernel::ThinkingFields {
        let Ok(seen) = self.seen.lock() else {
            return kernel::ThinkingFields::default();
        };
        match seen.thinking_fields_refused.get(identity) {
            Some(&(content, reasoning, at)) if now().saturating_sub(at) < TRUSTED_FOR.as_secs() => {
                kernel::ThinkingFields { content, reasoning }
            }
            _ => kernel::ThinkingFields::default(),
        }
    }

    /// Add `refused` to what this model's server is known to refuse.
    pub(crate) fn set_thinking_refused(&self, identity: &str, refused: kernel::ThinkingFields) {
        let known = self.thinking_refused(identity);
        self.update(|seen| {
            let entry = (
                known.content || refused.content,
                known.reasoning || refused.reasoning,
                now(),
            );
            seen.thinking_fields_refused
                .insert(identity.to_owned(), entry);
        });
    }

    pub(crate) fn set_images(&self, identity: &str, support: ImageSupport) {
        let takes = match support {
            ImageSupport::Supported => true,
            ImageSupport::Unsupported => false,
            ImageSupport::Unknown => return,
        };
        self.update(|seen| {
            seen.images.insert(identity.to_owned(), (takes, now()));
        });
    }

    /// Apply `change` over what other sessions saved meanwhile, then save it.
    fn update(&self, change: impl FnOnce(&mut Stored)) {
        let Ok(mut seen) = self.seen.lock() else {
            return;
        };
        if let Some(path) = &self.path {
            // Another session may have learned about other models meanwhile.
            let mut merged = read(path);
            merged.images.extend(std::mem::take(&mut seen.images));
            merged
                .thinking_fields_refused
                .extend(std::mem::take(&mut seen.thinking_fields_refused));
            *seen = merged;
        }
        change(&mut seen);
        if let Some(path) = &self.path
            && let Ok(json) = serde_json::to_vec_pretty(&*seen)
        {
            let scratch = path.with_extension(format!("{}.tmp", std::process::id()));
            if std::fs::write(&scratch, json).is_ok() && std::fs::rename(&scratch, path).is_err() {
                let _ = std::fs::remove_file(&scratch);
            }
        }
    }
}

fn read(path: &std::path::Path) -> Stored {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
#[path = "learned_tests.rs"]
mod tests;

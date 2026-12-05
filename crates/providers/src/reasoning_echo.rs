//! How a model's earlier thinking goes back to a chat-protocol server.
//!
//! A thinking model works across tool calls; without its earlier thinking it
//! plans each step again. So it goes back by default. Hosts whose schema has no
//! such field get none, and a server that refuses it is remembered.

use crate::ProviderProfile;
use crate::catalogue::ProviderRecord;
use crate::models_dev::ModelMeta;
use std::collections::BTreeMap;

/// The field most chat servers read thinking back from.
const FIELD: &str = "reasoning_content";

/// Hosts whose message schema refuses any thinking field.
const STRICT_HOSTS: [&str; 5] = [
    "mistral.ai",
    "groq.com",
    "cerebras.ai",
    "sambanova.ai",
    "hunyuan.cloud.tencent.com",
];

/// Models that refuse a tool-call turn sent back without its thinking.
const PADDED_MODELS: [&str; 2] = ["deepseek", "mimo"];
const PADDED_HOSTS: [&str; 4] = [
    "api.deepseek.com",
    "api.kimi.com",
    "moonshot.ai",
    "moonshot.cn",
];

/// How earlier assistant turns carry their thinking.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Echo {
    /// In `reasoning_content`.
    pub content: bool,
    /// In `reasoning`, which some local servers read instead.
    pub reasoning: bool,
    /// On every assistant turn, a blank in `reasoning_content` where there was none.
    pub pad: bool,
}

impl Echo {
    pub(crate) const OFF: Echo = Echo {
        content: false,
        reasoning: false,
        pad: false,
    };
    pub(crate) const PADDED: Echo = Echo {
        content: true,
        reasoning: false,
        pad: true,
    };

    pub(crate) fn sends(self) -> bool {
        self.content || self.reasoning
    }
}

/// How this server is sent thinking, without the fields it `refused` before.
pub(crate) fn mode(profile: &ProviderProfile, refused: kernel::ThinkingFields) -> Echo {
    let listed = || {
        let data = crate::catalogue::snapshot();
        listed_in(profile, &data.providers, &data.entries)
    };
    let host = reqwest::Url::parse(&profile.base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default();
    decided(
        profile.reasoning_echo,
        &host,
        &profile.model,
        refused,
        listed,
    )
}

/// The person's setting wins; then strict hosts, models that demand it, and the default. A field
/// the server refused is left out whatever the model, since a refusal proves it cannot be required.
fn decided(
    set: Option<bool>,
    host: &str,
    model: &str,
    refused: kernel::ThinkingFields,
    listed: impl FnOnce() -> Option<String>,
) -> Echo {
    let under = |domain: &&str| host == *domain || host.ends_with(&format!(".{domain}"));
    let model = model.to_ascii_lowercase();
    let wanted = match set {
        Some(false) => Echo::OFF,
        Some(true) => Echo::PADDED,
        None if STRICT_HOSTS.iter().any(under) => Echo::OFF,
        None if PADDED_HOSTS.iter().any(under)
            || PADDED_MODELS.iter().any(|name| model.contains(name))
            || listed().as_deref() == Some(FIELD) =>
        {
            Echo::PADDED
        }
        None => Echo {
            content: true,
            reasoning: local(host),
            pad: false,
        },
    };
    if set.is_some() {
        return wanted;
    }
    Echo {
        content: wanted.content && !refused.content,
        reasoning: wanted.reasoning && !refused.reasoning,
        pad: wanted.pad && !refused.content,
    }
}

/// A server on this machine or its network: loopback, private, link-local, mDNS or a bare name.
fn local(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host == "localhost" || host.ends_with(".local") || host.ends_with(".internal") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || (ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]))
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback() || ip.is_unspecified() || (ip.segments()[0] & 0xfe00) == 0xfc00
        }
        Err(_) => !host.is_empty() && !host.contains('.'),
    }
}

/// The field the catalogue says this model, on this server, wants its thinking in.
fn listed_in(
    profile: &ProviderProfile,
    providers: &[ProviderRecord],
    entries: &BTreeMap<String, ModelMeta>,
) -> Option<String> {
    // The provider the person picked, else every one this address belongs to.
    let own: Vec<&ProviderRecord> = match &profile.provider_id {
        Some(id) => {
            let picked = providers.iter();
            picked.filter(|p| p.id.eq_ignore_ascii_case(id)).collect()
        }
        None => at_address(profile, providers),
    };
    // A server the catalogue does not know: the model's name is all there is.
    if own.is_empty() {
        return crate::models_dev::thinking_field_in(profile, entries);
    }
    let model = profile.model.strip_prefix("models/");
    let model = model.unwrap_or(&profile.model);
    let lists = |provider: &&&ProviderRecord| {
        let listed = provider.models.iter();
        listed.into_iter().any(|m| m.id.eq_ignore_ascii_case(model))
    };
    match own.iter().find(lists) {
        Some(provider) => meta(provider, model, entries)?.thinking_field.clone(),
        // Not listed yet: as this server's other thinking models, where they agree.
        None => own.iter().find_map(|provider| agreed(provider, entries)),
    }
}

/// What the catalogue holds for one of a provider's own models.
fn meta<'a>(
    provider: &ProviderRecord,
    model: &str,
    entries: &'a BTreeMap<String, ModelMeta>,
) -> Option<&'a ModelMeta> {
    entries.get(&format!("{}/{model}", provider.id).to_lowercase())
}

/// The catalogue's providers whose server is the one this model is reached at.
fn at_address<'a>(
    profile: &ProviderProfile,
    providers: &'a [ProviderRecord],
) -> Vec<&'a ProviderRecord> {
    let host = |url: &str| {
        let url = reqwest::Url::parse(url).ok()?;
        url.host_str().map(str::to_ascii_lowercase)
    };
    let Some(own) = host(&profile.base_url) else {
        return Vec::new();
    };
    let here =
        |provider: &&ProviderRecord| provider.url.as_deref().and_then(host).as_ref() == Some(&own);
    providers.iter().filter(here).collect()
}

/// The one field every thinking model of `provider` wants, when they all want it.
fn agreed(provider: &ProviderRecord, entries: &BTreeMap<String, ModelMeta>) -> Option<String> {
    let thinks = |meta: &&ModelMeta| {
        let supported = crate::CapabilityState::Supported;
        let reasons = meta.capabilities.as_ref();
        meta.thinking_field.is_some() || reasons.is_some_and(|c| c.reasoning_state() == supported)
    };
    let own = provider.models.iter();
    let thinking = own
        .filter_map(|m| meta(provider, &m.id, entries))
        .filter(thinks);
    let fields: Vec<_> = thinking
        .map(|meta| meta.thinking_field.as_deref())
        .collect();
    // One model is not a pattern: two or more must say the same.
    let same = fields.len() > 1 && fields.iter().all(|field| *field == fields[0]);
    fields
        .first()
        .copied()
        .flatten()
        .filter(|_| same)
        .map(str::to_owned)
}

#[cfg(test)]
#[path = "reasoning_echo_tests.rs"]
mod tests;

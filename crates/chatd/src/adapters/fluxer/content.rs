//! Fluxer's messages into the one message model. The text and its marks are Discord's, so the
//! Discord adapter's converter does the work; here its addresses are made this instance's.
//! What only Fluxer's markdown has (tables, alerts, a fourth heading) is shown as it is typed.

use super::api::Site;
use super::model;
use crate::adapters::discord::content::{self, Files, Names};
use crate::adapters::discord::model as discord;
use discord::{Posted, User};
use protocol::{AccountKey, InviteState, MediaFile, MediaKind, MentionKind, Message, MessageInvite, MessageKind, Span, Style};

/// The pictures Fluxer draws for somebody who has none.
const FACES: u64 = 6;

impl Site {
    /// Where this instance keeps what the Discord converter wrote a Discord address for. An
    /// address that is not one stays; `None` when the instance has no such place.
    fn asset(&self, url: &str) -> Option<String> {
        let Some(path) = [discord::cdn(), discord::media()].into_iter().find_map(|base| url.strip_prefix(base.trim_end_matches('/'))).filter(|path| path.starts_with('/')) else {
            return Some(url.to_owned());
        };
        if let Some(face) = path.strip_prefix("/embed/avatars/") {
            return (!self.static_cdn.is_empty()).then(|| format!("{}/avatars/{face}", self.static_cdn));
        }
        if self.media.is_empty() {
            return None;
        }
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        if let Some(sticker) = path.strip_prefix("/stickers/").and_then(|name| name.split('.').next()) {
            let size = query.split('&').find(|part| part.starts_with("size=")).unwrap_or("size=160");
            return Some(format!("{}/stickers/{sticker}.webp?{size}&animated=true", self.media));
        }
        let path = match path.strip_prefix("/channel-icons/") {
            Some(icon) => format!("/icons/{icon}"),
            None => path.to_owned(),
        };
        let query = if query.is_empty() { String::new() } else { format!("?{query}") };
        Some(format!("{}{path}{query}", self.media))
    }

    /// A file the Discord types named, at this instance's address.
    pub(super) fn file(&self, (file, url): (MediaFile, String)) -> Option<(MediaFile, String)> {
        self.asset(&url).filter(|url| !url.is_empty()).map(|url| (file, url))
    }

    /// Somebody's picture: their own, or the one Fluxer gives them.
    pub(super) fn avatar(&self, user: &User) -> Option<(MediaFile, String)> {
        if user.avatar.as_deref().is_some_and(|hash| discord::cdn_token(hash)) {
            return self.file(user.avatar());
        }
        self.face(&user.id)
    }

    fn face(&self, user: &str) -> Option<(MediaFile, String)> {
        if self.static_cdn.is_empty() {
            return None;
        }
        let face = discord::number(user) % FACES;
        let file = MediaFile { width: 80, height: 80, ..MediaFile::new(format!("avatar:face:{face}"), MediaKind::Avatar) };
        Some((file, format!("{}/avatars/{face}.png", self.static_cdn)))
    }

    /// Where the instance's own web app shows a message, or a channel.
    pub(super) fn message_link(&self, guild: Option<&str>, channel: &str, message: &str) -> String {
        format!("{}/channels/{}/{channel}/{message}", self.webapp, guild.unwrap_or("@me"))
    }

    /// The channel (and perhaps the message) a link of this instance names.
    fn linked<'a>(&self, url: &'a str) -> Option<&'a str> {
        let mut parts = url.strip_prefix(self.webapp.as_str())?.strip_prefix("/channels/")?.split('/');
        let _space = parts.next()?;
        parts.next().map(|channel| channel.split(['?', '#']).next().unwrap_or_default()).filter(|channel| super::safe_id(channel))
    }

    /// The invite a link of this instance names.
    pub(super) fn invited<'a>(&self, url: &'a str) -> Option<&'a str> {
        let web = format!("{}/invite", self.webapp);
        let code = [self.invite.as_str(), web.as_str()].into_iter().filter(|base| !base.is_empty()).find_map(|base| url.strip_prefix(base)?.strip_prefix('/'))?;
        let code = code.split(['?', '#', '/']).next().unwrap_or_default();
        (!code.is_empty() && code.len() <= 64 && code.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))).then_some(code)
    }
}

/// Everything about where a message is that it does not say itself.
pub(super) struct Place<'a> {
    pub account: &'a AccountKey,
    pub me: &'a str,
    pub guild: Option<&'a str>,
    pub names: &'a dyn Names,
    /// What the author goes by here when it is not what the message says.
    pub author: Option<String>,
    pub site: &'a Site,
}

/// The pages of a server that the Discord converter links to by name.
const PAGES: [&str; 3] = ["channel-browser", "customize-community", "home"];

/// A message and every file it refers to. `mentions_me` is left false, as the Discord converter
/// leaves it: the caller knows the user's settings.
pub(super) fn message(posted: &Posted, place: &Place) -> (Message, Files) {
    let site = place.site;
    let with = content::Place { account: place.account, me: place.me, guild: place.guild, names: place.names, author: place.author.clone(), blur_explicit: true };
    let (mut message, files) = content::message(posted, &with);
    let mut kept = Files::default();
    kept.files = files.files.into_iter().filter_map(|file| site.file(file)).collect();
    kept.sizes = files.sizes.into_iter().map(|(id, sizes)| (id, sizes.into_iter().filter_map(|(size, url)| Some((size, site.asset(&url)?))).collect())).collect();

    let nobody = posted.author.as_ref().is_none_or(|author| author.avatar.is_none()) && posted.member.as_ref().is_none_or(|member| member.avatar.is_none());
    if nobody {
        let face = posted.author.as_ref().and_then(|author| site.face(&author.id));
        message.sender.avatar = face.as_ref().map(|(file, _)| file.clone());
        kept.files.extend(face);
    }

    let link = site.message_link(place.guild, &posted.channel_id, &posted.id);
    if let MessageKind::Unsupported { link: shown } = &mut message.kind {
        shown.clone_from(&link);
    }
    message.permalink = link;
    if let Some(forwarded) = message.forwarded.as_mut() {
        // Fluxer opens a message by its channel; without one there is nowhere to go.
        forwarded.link = match posted.message_reference.as_ref().map(|from| (from.guild_id.as_deref(), from.channel_id.as_deref(), from.message_id.as_deref())) {
            Some((guild, Some(channel), Some(message))) => site.message_link(guild, channel, message),
            _ => String::new(),
        };
    }
    message.invites = links(site, &mut message.spans);
    (message, kept)
}

/// Makes the links of a text this instance's: a link to one of its channels opens here, and the
/// pages named by a mark lead to it and not to Discord. Answers the invites among them.
fn links(site: &Site, spans: &mut Vec<Span>) -> Vec<MessageInvite> {
    let mut opens = Vec::new();
    let mut invites: Vec<MessageInvite> = Vec::new();
    for span in spans.iter_mut() {
        let Style::Link { url } = &mut span.style else { continue };
        if let Some(rest) = url.strip_prefix("https://discord.com/channels/").filter(|rest| rest.split_once('/').is_some_and(|(_, page)| PAGES.contains(&page))) {
            // A pasted link to Discord itself never ends in one of these pages.
            *url = format!("{}/channels/{}", site.webapp, rest.split('/').next().unwrap_or("@me"));
        } else if let Some(channel) = site.linked(url) {
            opens.push(Span { style: Style::Mention { kind: MentionKind::Channel, id: channel.to_owned() }, ..span.clone() });
        } else if let Some(code) = site.invited(url) {
            if invites.len() < protocol::MESSAGE_INVITES_LIMIT && !invites.iter().any(|known| known.code == code) {
                invites.push(MessageInvite { code: code.to_owned(), url: url.clone(), state: InviteState::Unresolved, ..MessageInvite::default() });
            }
        }
    }
    spans.extend(opens);
    invites
}

/// The row People keeps. `name` wins over the user's own (a nickname the user gave a friend).
pub(super) fn person(site: &Site, user: &User, name: Option<&str>) -> crate::store::PersonRow {
    crate::store::PersonRow {
        id: user.id.clone(),
        name: name.filter(|name| !name.is_empty()).unwrap_or_else(|| user.name()).to_owned(),
        handle: model::handle(user, site.tags),
        avatar: site.avatar(user).map(|(file, _)| file.id),
        bot: user.bot,
        ..crate::store::PersonRow::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Known;
    impl Names for Known {
        fn user(&self, id: &str) -> Option<String> {
            (id == "2").then(|| "Bo".to_owned())
        }
        fn role(&self, _: &str) -> Option<String> {
            None
        }
        fn channel(&self, id: &str) -> Option<String> {
            (id == "21").then(|| "plans".to_owned())
        }
        fn space(&self, _: &str) -> Option<String> {
            None
        }
        fn discord_links(&self) -> bool {
            false
        }
    }

    fn site() -> Site {
        Site {
            api: "https://chat.example.com/api".into(),
            media: "https://chat.example.com/media".into(),
            static_cdn: "https://chat.example.com/static".into(),
            webapp: "https://chat.example.com".into(),
            invite: "https://chat.example.com/invite".into(),
            ..Site::default()
        }
    }

    fn shown(value: serde_json::Value) -> (Message, Files) {
        let account = AccountKey { network: protocol::Network::Fluxer, account: "a".into() };
        let posted = model::posted(&value).unwrap();
        message(&posted, &Place { account: &account, me: "2", guild: Some("9"), names: &Known, author: None, site: &site() })
    }

    #[test]
    fn a_messages_files_and_links_are_the_instances() {
        let (message, files) = shown(json!({"id": "100", "channel_id": "21", "type": 0, "content": "hi <@2> <:wave:55>", "author": {"id": "7", "username": "ana", "discriminator": "0420"},
            "stickers": [{"id": "5", "name": "wave", "animated": true}],
            "attachments": [{"id": "8", "filename": "a.png", "content_type": "image/png", "size": 9, "width": 900, "height": 900, "url": "https://chat.example.com/media/attachments/21/8/a.png?ex=1&hm=2", "proxy_url": "https://chat.example.com/media/attachments/21/8/a.png?ex=1&hm=2"}]}));
        assert!(message.text.contains("@Bo"));
        assert_eq!(message.permalink, "https://chat.example.com/channels/9/21/100");
        assert_eq!(message.sender.avatar.as_ref().unwrap().id, "avatar:face:1");
        assert!(files.files.iter().any(|(_, url)| url == "https://chat.example.com/static/avatars/1.png"));
        assert!(files.files.iter().any(|(_, url)| url.starts_with("https://chat.example.com/media/emojis/55.webp")));
        assert!(files.files.iter().any(|(_, url)| url == "https://chat.example.com/media/stickers/5.webp?size=160&animated=true"));
        for (file, url) in &files.files {
            assert!(site().holds(url), "{} is asked of {url}", file.id);
        }
        for (_, url) in files.sizes.iter().flat_map(|(_, sizes)| sizes) {
            assert!(site().holds(url), "{url}");
        }
    }

    #[test]
    fn a_link_to_a_channel_here_opens_here_and_one_to_discord_is_only_a_link() {
        let (message, _) = shown(json!({"id": "100", "channel_id": "21", "type": 0, "author": {"id": "7", "username": "ana"},
            "content": "https://chat.example.com/channels/9/21/99 https://discord.com/channels/1/2/3 https://chat.example.com/invite/abc https://discord.gg/xyz"}));
        let mentions: Vec<&str> = message.spans.iter().filter_map(|span| match &span.style { Style::Mention { id, .. } => Some(id.as_str()), _ => None }).collect();
        assert_eq!(mentions, ["21"]);
        assert_eq!(message.invites.iter().map(|invite| invite.code.as_str()).collect::<Vec<_>>(), ["abc"]);
        assert!(message.spans.iter().any(|span| matches!(&span.style, Style::Link { url } if url == "https://discord.com/channels/1/2/3")));
    }

    #[test]
    fn a_forward_leads_to_its_message_here() {
        let (message, _) = shown(json!({"id": "100", "channel_id": "21", "type": 0, "content": "", "author": {"id": "7", "username": "ana"},
            "message_reference": {"type": 1, "guild_id": "9", "channel_id": "22", "message_id": "50"}, "message_snapshots": [{"type": 0, "content": "first words", "mentions": ["2"]}]}));
        assert!(message.text.contains("first words"));
        assert_eq!(message.forwarded.unwrap().link, "https://chat.example.com/channels/9/22/50");
    }
}

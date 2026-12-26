use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::Value;
use session::{ApiResponse, GRAPH, Method, Request, Scope, Session};

use crate::error::{Error, Result};
use crate::models::{Channel, Message, Tag, Team, User};
use crate::page::Page;
use crate::urls;

pub const MESSAGE_PAGE_SIZE: usize = 50;
pub const BATCH_SIZE: usize = 20;
const PEOPLE_PAGE_SIZE: usize = 10;

pub struct Graph {
    session: Session,
    home_drive: Option<Session>,
    media_session: Session,
}

impl Graph {
    pub fn new(session: Session) -> Self {
        Graph {
            media_session: session.with_independent_page_queue(),
            session,
            home_drive: None,
        }
    }

    /// Chat files go to the OneDrive of `home`, the account's home tenant.
    /// For a guest org, where the account has no OneDrive.
    pub fn with_home_drive(mut self, home: Session) -> Self {
        self.home_drive = Some(home);
        self
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// The session that owns the file. A home-drive file with no home session is an error:
    /// falling back to the guest session would delete or share it in the wrong tenant.
    pub(crate) fn drive_session(&self, home: bool) -> Result<&Session> {
        if !home {
            return Ok(&self.session);
        }
        self.home_drive.as_ref().ok_or_else(|| {
            Error::Upload(
                "the file is in the home drive, but this session has no home tenant".into(),
            )
        })
    }

    pub(crate) fn has_home_drive(&self) -> bool {
        self.home_drive.is_some()
    }

    /// Incoming chat images can load while the Teams page is busy syncing conversations.
    pub fn media_session(&self) -> &Session {
        &self.media_session
    }

    pub async fn me(&self) -> Result<User> {
        let body = self
            .get(&urls::me(), &Scope::graph("User.ReadBasic.All"))
            .await?;
        Ok(serde_json::from_value(body)?)
    }

    pub async fn joined_teams(&self) -> Result<Vec<Team>> {
        self.get_all(&urls::joined_teams(), Scope::graph("Team.ReadBasic.All"))
            .await
    }

    pub async fn team_tags(&self, team_id: &str) -> Result<Vec<Tag>> {
        self.get_all(&urls::team_tags(team_id), Scope::graph("TeamworkTag.Read"))
            .await
    }

    pub async fn channels(&self, team_id: &str) -> Result<Vec<Channel>> {
        self.get_all(
            &urls::channels(team_id),
            Scope::graph("Channel.ReadBasic.All"),
        )
        .await
    }

    pub async fn channel_description(&self, team_id: &str, channel_id: &str) -> Result<String> {
        let body = self
            .get(
                &urls::channel_description(team_id, channel_id),
                &Scope::graph("Channel.ReadBasic.All"),
            )
            .await?;
        Ok(body
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    pub async fn channels_for_teams(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<Result<Vec<Channel>>>> {
        let scope = Scope::graph("Channel.ReadBasic.All");
        let mut listings = Vec::with_capacity(team_ids.len());
        for chunk in team_ids.chunks(BATCH_SIZE) {
            let requests: Vec<Request> = chunk
                .iter()
                .map(|team_id| Request::get(urls::channels(team_id)))
                .collect();
            let answers = self.session.batch(&requests, &scope).await?;
            for (request, answer) in requests.iter().zip(answers) {
                listings.push(self.collect_pages(&request.url, answer, &scope).await);
            }
        }
        Ok(listings)
    }

    pub async fn channel_message(
        &self,
        team_id: &str,
        channel_id: &str,
        message_id: &str,
    ) -> Result<Message> {
        let url = urls::channel_message(team_id, channel_id, message_id);
        let body = self
            .get(&url, &Scope::graph("ChannelMessage.Read.All"))
            .await?;
        Ok(serde_json::from_value(body)?)
    }

    pub async fn channel_reply(
        &self,
        team_id: &str,
        channel_id: &str,
        message_id: &str,
        reply_id: &str,
    ) -> Result<Message> {
        let url = urls::channel_reply(team_id, channel_id, message_id, reply_id);
        let body = self
            .get(&url, &Scope::graph("ChannelMessage.Read.All"))
            .await?;
        Ok(serde_json::from_value(body)?)
    }

    pub async fn channel_replies(
        &self,
        team_id: &str,
        channel_id: &str,
        root_ids: &[String],
    ) -> Result<Vec<Result<Vec<Message>>>> {
        let scope = Scope::graph("ChannelMessage.Read.All");
        let mut listings = Vec::with_capacity(root_ids.len());
        for chunk in root_ids.chunks(BATCH_SIZE) {
            let requests: Vec<Request> = chunk
                .iter()
                .map(|root_id| {
                    Request::get(urls::channel_replies(
                        team_id,
                        channel_id,
                        root_id,
                        MESSAGE_PAGE_SIZE,
                    ))
                })
                .collect();
            let answers = self.session.batch(&requests, &scope).await?;
            for (request, answer) in requests.iter().zip(answers) {
                listings.push(self.collect_pages(&request.url, answer, &scope).await);
            }
        }
        Ok(listings)
    }

    pub async fn channel_delta(
        &self,
        team_id: &str,
        channel_id: &str,
        modified_after: Option<DateTime<Utc>>,
    ) -> Result<Page<Message>> {
        let url = urls::channel_delta(team_id, channel_id, modified_after);
        self.get_page(&url, Scope::graph("ChannelMessage.Read.All"))
            .await
    }

    pub async fn search_people(&self, query: &str) -> Result<Vec<User>> {
        let scope = Scope::graph("User.ReadBasic.All");
        let query = query.trim();
        if query.contains('@') {
            return Ok(self
                .get_page::<User>(&urls::user_by_address(query), scope)
                .await?
                .items);
        }
        match self.search_users(query, true, &scope).await {
            Ok(users) => Ok(users),
            Err(_) => self.search_users(query, false, &scope).await,
        }
    }

    async fn search_users(
        &self,
        query: &str,
        with_alias: bool,
        scope: &Scope,
    ) -> Result<Vec<User>> {
        let mut request = Request::get(urls::people_search(query, PEOPLE_PAGE_SIZE, with_alias));
        request
            .headers
            .push(("ConsistencyLevel".to_owned(), "eventual".to_owned()));
        let answer = self
            .session
            .batch(std::slice::from_ref(&request), scope)
            .await?
            .remove(0);
        if !answer.is_success() {
            return Err(session::Error::api(answer.status, &request.url, answer.body).into());
        }
        Ok(Page::<User>::parse(answer.body, scope.clone())?.items)
    }

    pub async fn channel_messages(
        &self,
        team_id: &str,
        channel_id: &str,
        top: usize,
    ) -> Result<Page<Message>> {
        let url = urls::channel_messages(team_id, channel_id, top.clamp(1, MESSAGE_PAGE_SIZE));
        self.channel_message_page(team_id, channel_id, &url).await
    }

    pub async fn channel_messages_at(
        &self,
        team_id: &str,
        channel_id: &str,
        next_link: &str,
    ) -> Result<Page<Message>> {
        if !same_channel_message_collection(team_id, channel_id, next_link) {
            return Err(Error::ForeignNextLink);
        }
        self.channel_message_page(team_id, channel_id, next_link)
            .await
    }

    async fn channel_message_page(
        &self,
        team_id: &str,
        channel_id: &str,
        url: &str,
    ) -> Result<Page<Message>> {
        let scope = Scope::graph("ChannelMessage.Read.All");
        let body = self.get(url, &scope).await?;
        validate_channel_message_page(team_id, channel_id, &body)?;
        Page::parse(body, scope)
    }

    pub async fn channel_delta_at(&self, link: &str) -> Result<Page<Message>> {
        self.get_page(link, Scope::graph("ChannelMessage.Read.All"))
            .await
    }

    pub async fn next_page<T: DeserializeOwned>(&self, page: &Page<T>) -> Result<Option<Page<T>>> {
        let Some(link) = page.next_link.as_deref() else {
            return Ok(None);
        };
        Ok(Some(self.get_page(link, page.scope.clone()).await?))
    }

    pub(crate) async fn get(&self, url: &str, scope: &Scope) -> Result<Value> {
        ensure_graph_url(url)?;
        Ok(self
            .session
            .request(Method::Get, url, scope, None)
            .await?
            .body)
    }

    async fn get_page<T: DeserializeOwned>(&self, url: &str, scope: Scope) -> Result<Page<T>> {
        let body = self.get(url, &scope).await?;
        Page::parse(body, scope)
    }

    async fn collect_pages<T: DeserializeOwned>(
        &self,
        url: &str,
        answer: ApiResponse,
        scope: &Scope,
    ) -> Result<Vec<T>> {
        if !answer.is_success() {
            return Err(session::Error::api(answer.status, url, answer.body).into());
        }
        let mut page: Page<T> = Page::parse(answer.body, scope.clone())?;
        let mut items = std::mem::take(&mut page.items);
        while let Some(mut next) = self.next_page(&page).await? {
            items.append(&mut std::mem::take(&mut next.items));
            page = next;
        }
        Ok(items)
    }

    pub(crate) async fn get_all<T: DeserializeOwned>(
        &self,
        url: &str,
        scope: Scope,
    ) -> Result<Vec<T>> {
        let mut page: Page<T> = self.get_page(url, scope).await?;
        let mut items = std::mem::take(&mut page.items);
        while let Some(mut next) = self.next_page(&page).await? {
            items.append(&mut std::mem::take(&mut next.items));
            page = next;
        }
        Ok(items)
    }
}

const MAX_CHANNEL_HISTORY_LINK_BYTES: usize = 16 * 1024;

fn valid_percent_escapes(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    !bytes.iter().enumerate().any(|(i, b)| {
        *b == b'%'
            && !bytes
                .get(i + 1..i + 3)
                .is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit))
    })
}

fn decoded_segment(raw: &str) -> Option<String> {
    if !valid_percent_escapes(raw) {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .ok()?;
    if decoded.is_empty()
        || matches!(decoded.as_ref(), "." | "..")
        || decoded.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '%' | '?' | '#')
        })
    {
        return None;
    }
    Some(decoded.into_owned())
}

/// The Graph channel message continuation is an opaque service cursor, not
/// authority to access another collection. Compare decoded team/channel
/// identities, preserving exactly the original URL/token when accepted.
fn same_channel_message_collection(team: &str, channel: &str, link: &str) -> bool {
    if link.len() > MAX_CHANNEL_HISTORY_LINK_BYTES
        || link.contains(['#', '\\'])
        || link.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let Some((path, query)) = link
        .strip_prefix(GRAPH)
        .and_then(|s| s.strip_prefix("/v1.0/"))
        .and_then(|s| s.split_once('?'))
    else {
        return false;
    };
    let parts: Vec<_> = path.split('/').collect();
    if !matches!(parts.as_slice(), ["teams", t, "channels", c, "messages"] if decoded_segment(t).as_deref()==Some(team) && decoded_segment(c).as_deref()==Some(channel))
    {
        return false;
    }
    let mut keys = std::collections::HashSet::new();
    let mut continuation = false;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        let Some(key) = decoded_segment(key) else {
            return false;
        };
        let key = key.strip_prefix('$').unwrap_or(&key).to_ascii_lowercase();
        if key.is_empty()
            || !keys.insert(key.clone())
            || value.is_empty()
            || !valid_percent_escapes(value)
        {
            return false;
        }
        match key.as_str() {
            "skiptoken" => {
                if continuation {
                    return false;
                }
                continuation = true;
            }
            // Some service builds preserve a numeric cursor. It still cannot
            // change the already checked channel or request another expansion.
            "skip" => {
                if continuation
                    || !value.bytes().all(|b| b.is_ascii_digit())
                    || value.parse::<u64>().is_err()
                {
                    return false;
                }
                continuation = true;
            }
            "top" => {
                if !value.bytes().all(|b| b.is_ascii_digit())
                    || !value
                        .parse::<usize>()
                        .ok()
                        .is_some_and(|n| (1..=MESSAGE_PAGE_SIZE).contains(&n))
                {
                    return false;
                }
            }
            "expand" => {
                if decoded_segment(value).as_deref() != Some("replies") {
                    return false;
                }
            }
            _ => return false,
        }
    }
    continuation
}

fn valid_channel_message_identity(team: &str, channel: &str, raw: &Value) -> bool {
    if !raw.is_object() || raw.get("chatId").is_some_and(|value| !value.is_null()) {
        return false;
    }
    match raw.get("channelIdentity") {
        None | Some(Value::Null) => true, // Some service payloads omit it; the requested URL is still pinned.
        Some(identity) => {
            identity.get("teamId").and_then(Value::as_str) == Some(team)
                && identity.get("channelId").and_then(Value::as_str) == Some(channel)
        }
    }
}

fn validate_channel_message_page(team: &str, channel: &str, body: &Value) -> Result<()> {
    let invalid =
        || Error::Decode("channel history response did not match the selected channel".into());
    let roots = body
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if roots.len() > MESSAGE_PAGE_SIZE {
        return Err(invalid());
    }
    for raw in roots {
        if !valid_channel_message_identity(team, channel, raw)
            || raw.get("replyToId").is_some_and(|value| !value.is_null())
        {
            return Err(invalid());
        }
        let root_id = raw
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(invalid)?;
        match raw.get("replies") {
            None => {}
            Some(Value::Array(replies)) if replies.len() <= 1000 => {
                for reply in replies {
                    if !valid_channel_message_identity(team, channel, reply)
                        || reply.get("replyToId").and_then(Value::as_str) != Some(root_id)
                        || reply.get("replies").is_some_and(|v| {
                            !v.is_null() && !v.as_array().is_some_and(Vec::is_empty)
                        })
                    {
                        return Err(invalid());
                    }
                }
            }
            _ => return Err(invalid()),
        }
    }
    match body.get("@odata.nextLink") {
        None | Some(Value::Null) => {}
        Some(Value::String(link)) if same_channel_message_collection(team, channel, link) => {}
        _ => return Err(Error::ForeignNextLink),
    }
    Ok(())
}

pub(crate) fn ensure_graph_url(url: &str) -> Result<()> {
    match url.strip_prefix(GRAPH) {
        Some(rest) if rest.starts_with('/') => Ok(()),
        _ => Err(Error::ForeignNextLink),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_graph_urls_only() {
        assert!(ensure_graph_url("https://graph.microsoft.com/v1.0/me/chats?$skiptoken=x").is_ok());
        assert!(ensure_graph_url("https://graph.microsoft.com.evil.example/v1.0/me").is_err());
        assert!(ensure_graph_url("https://example.com/v1.0/me").is_err());
    }
    const TEAM: &str = "team-123";
    const CHANNEL: &str = "19:abc@thread.tacv2";
    const ROOT: &str =
        "https://graph.microsoft.com/v1.0/teams/team-123/channels/19%3Aabc%40thread.tacv2/messages";

    #[test]
    fn channel_history_cursor_stays_in_exact_collection() {
        for suffix in [
            "?$skiptoken=opaque%2B%2F%3D",
            "?%24top=50&%24expand=replies&%24skiptoken=a",
            "?$skip=50&$top=20",
        ] {
            assert!(same_channel_message_collection(
                TEAM,
                CHANNEL,
                &format!("{ROOT}{suffix}")
            ));
        }
        assert!(same_channel_message_collection(
            TEAM,
            CHANNEL,
            "https://graph.microsoft.com/v1.0/teams/team-123/channels/19:abc@thread.tacv2/messages?$skiptoken=a"
        ));
        for link in [
            ROOT.replace("team-123", "team-456"),
            ROOT.replace("19%3Aabc", "19%3Aother"),
            ROOT.replace("https://", "http://"),
            ROOT.replace("graph.microsoft.com", "graph.microsoft.com:443"),
            ROOT.replace("graph.microsoft.com", "graph.microsoft.com.evil.test"),
            ROOT.replace("graph.microsoft.com", "graph.microsoft.com@evil.test"),
            ROOT.replace("/v1.0/", "/beta/"),
            ROOT.replace("/teams/", "/teams/../teams/"),
            ROOT.replace("19%3Aabc", "19%3Aabc%2F"),
            format!("{ROOT}/123/replies"),
        ] {
            assert!(!same_channel_message_collection(
                TEAM,
                CHANNEL,
                &format!("{link}?$skiptoken=a")
            ));
        }
        for suffix in [
            "?$skiptoken=a#fragment",
            "?$skiptoken=a&$skiptoken=b",
            "?$skiptoken=a&skip=1",
            "?$skiptoken=%ZZ",
            "?$skiptoken=",
            "?$$skiptoken=x",
            "?$top=50",
            "?$skiptoken=a&$top=51",
            "?$skiptoken=a&$expand=attachments",
            "?$skiptoken=a&$filter=x",
            "?$skiptoken=a b",
            "?$skiptoken=a&",
        ] {
            assert!(!same_channel_message_collection(
                TEAM,
                CHANNEL,
                &format!("{ROOT}{suffix}")
            ));
        }
    }

    #[test]
    fn channel_history_rejects_mismatched_page_before_ingest() {
        use serde_json::json;
        let root = json!({
            "id": "root",
            "chatId": null,
            "replyToId": null,
            "channelIdentity": {"teamId": TEAM, "channelId": CHANNEL},
            "replies": [
                {"id": "reply", "replyToId": "root",
                 "channelIdentity": {"teamId": TEAM, "channelId": CHANNEL}}
            ]
        });
        let page = json!({"value": [root.clone()], "@odata.nextLink": format!("{ROOT}?$skiptoken=opaque")});
        assert!(validate_channel_message_page(TEAM, CHANNEL, &page).is_ok());
        assert!(
            validate_channel_message_page(TEAM, CHANNEL, &json!({"value":[{"id":"old"}]})).is_ok()
        );
        for (pointer, value) in [
            ("/value/0/channelIdentity/teamId", json!("other-team")),
            ("/value/0/channelIdentity/channelId", json!("other-channel")),
            ("/value/0/chatId", json!("other-chat")),
            ("/value/0/replyToId", json!("other-root")),
            ("/value/0/replies/0/replyToId", json!("other-root")),
            (
                "/value/0/replies/0/channelIdentity/channelId",
                json!("other-channel"),
            ),
            (
                "/@odata.nextLink",
                json!(format!(
                    "{}?$skiptoken=a",
                    ROOT.replace("team-123", "other-team")
                )),
            ),
        ] {
            let mut bad = page.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            assert!(validate_channel_message_page(TEAM, CHANNEL, &bad).is_err());
        }
        assert!(validate_channel_message_page(TEAM, CHANNEL, &json!({})).is_err());
        assert!(
            validate_channel_message_page(
                TEAM,
                CHANNEL,
                &json!({"value":vec![root; MESSAGE_PAGE_SIZE + 1]})
            )
            .is_err()
        );
    }
}

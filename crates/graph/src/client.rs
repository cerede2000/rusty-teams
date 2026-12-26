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

/// A single, verified channel history page. Its continuation is opaque and
/// deliberately not included in Debug or UI-facing values.
pub struct ChannelHistoryPage {
    pub items: Vec<Message>,
    pub next_cursor: Option<session::ChannelHistoryCursor>,
    /// Reply pagination is not followed by this reader.
    pub replies_partial: bool,
}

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

    /// One explicit older channel page, using only the original session and
    /// validated collection. The normal channel sync remains unchanged.
    pub async fn channel_history_page_once(
        &self,
        expected_key: (u64, u64),
        team_id: &str,
        channel_id: &str,
        next_link: &str,
        stopped: &std::sync::atomic::AtomicBool,
    ) -> std::result::Result<ChannelHistoryPage, session::ChannelHistoryError> {
        let cursor = session::ChannelHistoryCursor::parse(team_id, channel_id, next_link)?;
        let body = self
            .session
            .read_channel_history_once(expected_key, &cursor, stopped)
            .await?;
        let current = || {
            !stopped.load(std::sync::atomic::Ordering::Acquire)
                && self.session.cache_key() == expected_key
                && !self.session.is_revoked()
        };
        if !current() {
            return Err(session::ChannelHistoryError::Stopped);
        }
        let page = project_channel_history_page(team_id, channel_id, &cursor, body)?;
        if !current() {
            return Err(session::ChannelHistoryError::Stopped);
        }
        Ok(page)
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

fn same_channel_message_collection(team: &str, channel: &str, link: &str) -> bool {
    session::channel_history_collection_matches(team, channel, link)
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

/// Verify all rows before projecting them into the typed message model. No raw
/// invalid payload or continuation is included in any error.
fn project_channel_history_page(
    team: &str,
    channel: &str,
    cursor: &session::ChannelHistoryCursor,
    body: Value,
) -> std::result::Result<ChannelHistoryPage, session::ChannelHistoryError> {
    use session::ChannelHistoryError;
    validate_channel_message_page(team, channel, &body)
        .map_err(|_| ChannelHistoryError::InvalidResponse)?;
    if body.get("@odata.deltaLink").is_some_and(|v| !v.is_null()) {
        return Err(ChannelHistoryError::InvalidResponse);
    }

    let roots = body["value"]
        .as_array()
        .ok_or(ChannelHistoryError::InvalidResponse)?;
    const MAX_RECORDS: usize = 2000;
    let mut ids = std::collections::HashSet::new();
    let mut replies_partial = false;
    for root in roots {
        if root.get("replies").is_none()
            || root
                .get("replies@odata.nextLink")
                .is_some_and(|v| !v.is_null())
        {
            replies_partial = true;
        }
        let rows = std::iter::once(root).chain(
            root.get("replies")
                .and_then(Value::as_array)
                .into_iter()
                .flatten(),
        );
        for row in rows {
            let id = row
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| {
                    !id.is_empty()
                        && id.len() <= 512
                        && !id.chars().any(|c| c.is_control() || c.is_whitespace())
                })
                .ok_or(ChannelHistoryError::InvalidResponse)?;
            if ids.len() == MAX_RECORDS {
                return Err(ChannelHistoryError::Limit);
            }
            if !ids.insert(id) {
                return Err(ChannelHistoryError::InvalidResponse);
            }
        }
    }
    let next_cursor = match body.get("@odata.nextLink").and_then(Value::as_str) {
        Some(link) => {
            let next = session::ChannelHistoryCursor::parse(team, channel, link)?;
            if next.equivalent_position(cursor) {
                return Err(ChannelHistoryError::InvalidCursor);
            }
            Some(next)
        }
        None => None,
    };
    let page = Page::<Message>::parse(body, Scope::graph("ChannelMessage.Read.All"))
        .map_err(|_| ChannelHistoryError::InvalidResponse)?;
    Ok(ChannelHistoryPage {
        items: page.items,
        next_cursor,
        replies_partial,
    })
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
    #[test]
    fn strict_channel_history_projects_one_page_without_following_replies() {
        use serde_json::json;
        let current = session::ChannelHistoryCursor::parse(
            TEAM,
            CHANNEL,
            &format!("{ROOT}?$skiptoken=first"),
        )
        .unwrap();
        let reply = json!({"id":"reply","replyToId":"root"});
        let page = json!({
            "value":[{"id":"root","replies":[reply],
                "replies@odata.nextLink":"https://untrusted.invalid/never-follow"}],
            "@odata.nextLink":format!("{ROOT}?$skiptoken=second")
        });
        let result = project_channel_history_page(TEAM, CHANNEL, &current, page.clone()).unwrap();
        assert_eq!(result.items[0].id, "root");
        assert_eq!(result.items[0].replies[0].id, "reply");
        assert!(result.replies_partial);
        assert_eq!(
            result.next_cursor.unwrap().as_str(),
            format!("{ROOT}?$skiptoken=second")
        );

        let mut cycle = page.clone();
        cycle["@odata.nextLink"] = json!(current.as_str());
        assert!(matches!(
            project_channel_history_page(TEAM, CHANNEL, &current, cycle),
            Err(session::ChannelHistoryError::InvalidCursor)
        ));
        let duplicate = json!({"value":[{"id":"root"},{"id":"root"}]});
        assert!(matches!(
            project_channel_history_page(TEAM, CHANNEL, &current, duplicate),
            Err(session::ChannelHistoryError::InvalidResponse)
        ));
        let duplicate_reply =
            json!({"value":[{"id":"root","replies":[{"id":"root","replyToId":"root"}]}]});
        assert!(matches!(
            project_channel_history_page(TEAM, CHANNEL, &current, duplicate_reply),
            Err(session::ChannelHistoryError::InvalidResponse)
        ));
        let malformed = json!({"value":[{"id":"root","attachments":"private response"}]});
        assert!(matches!(
            project_channel_history_page(TEAM, CHANNEL, &current, malformed),
            Err(session::ChannelHistoryError::InvalidResponse)
        ));
        let delta = json!({"value":[], "@odata.deltaLink":"https://untrusted.invalid/"});
        assert!(matches!(
            project_channel_history_page(TEAM, CHANNEL, &current, delta),
            Err(session::ChannelHistoryError::InvalidResponse)
        ));
    }

    #[test]
    fn strict_channel_history_bounds_aggregate_records() {
        use serde_json::json;
        let current = session::ChannelHistoryCursor::parse(
            TEAM,
            CHANNEL,
            &format!("{ROOT}?$skiptoken=first"),
        )
        .unwrap();
        let roots: Vec<Value> = (0..2)
            .map(|r| {
                let root = format!("root-{r}");
                let replies: Vec<Value> = (0..1000)
                    .map(|i| json!({"id":format!("reply-{r}-{i}"),"replyToId":root}))
                    .collect();
                json!({"id":root,"replies":replies})
            })
            .collect();
        assert!(matches!(
            project_channel_history_page(TEAM, CHANNEL, &current, json!({"value":roots})),
            Err(session::ChannelHistoryError::Limit)
        ));
    }
}

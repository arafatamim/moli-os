//! The camera's microSD past: clips listed through DVRIP `mediaFileFind`
//! and played from the RTSP playback URL through ffmpeg (fragmented MP4).
//! Read only; the password never appears in `Debug`, errors or logs.

use std::collections::HashMap;
use std::io::{BufReader, Read as _};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::Bytes;
use futures::StreamExt as _;
use moli_runtime::BoxFuture;
use moli_runtime::media::{
    MediaReply, Recorded, ReviewItem, ReviewMedia, ReviewSource, Zone,
};
use serde_json::{Value as Json, json};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use crate::dvrip::Dvrip;
use crate::live;

const MAX_CLIPS: usize = 5000;
const PAGE: usize = 100;
/// Clips closer than this are one stretch on the timeline (seconds).
const GAP: f64 = 1.0;
const MAX_SPAN_SECS: i64 = 3600;
const MAX_SPAN: f64 = 3600.0;
const STDERR_MAX: usize = 8192;
const CHUNK: usize = 64 * 1024;
const RANGE_EPSILON: f64 = 1e-6;
const IMAGE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
const IMAGE_CACHE_MAX: usize = 64;
const EVENT_FRAME_SPAN: f64 = 5.0;
const PERSON_EVENTS: [&str; 3] = ["SmartMotionHuman", "SmartMotionPerson", "HumanDetection"];

#[derive(Clone, Debug)]
struct QueryCache {
    after: f64,
    before: f64,
    recorded: Vec<Recorded>,
    items: Vec<ReviewItem>,
}

pub struct Review {
    host: String,
    port: u16,
    user: String,
    password: String,
    ffmpeg: String,
    clock: Mutex<Option<CameraClock>>,
    playback: Arc<Semaphore>,
    query: Mutex<()>,
    cache: Mutex<Option<QueryCache>>,
    images: Mutex<HashMap<String, Arc<Vec<u8>>>>,
}

impl std::fmt::Debug for Review {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Review")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("ffmpeg", &self.ffmpeg)
            .finish_non_exhaustive()
    }
}

impl Review {
    #[must_use]
    pub fn new(host: String, port: u16, user: String, password: String, ffmpeg: String) -> Self {
        Self {
            host,
            port,
            user,
            password,
            ffmpeg,
            clock: Mutex::new(None),
            playback: Arc::new(Semaphore::new(1)),
            query: Mutex::new(()),
            cache: Mutex::new(None),
            images: Mutex::new(HashMap::new()),
        }
    }
}

impl ReviewSource for Review {
    fn review(&self, after: f64, before: f64) -> BoxFuture<'_, anyhow::Result<Vec<ReviewItem>>> {
        Box::pin(async move {
            let (_, items) = self.query_between(after, before).await?;
            Ok(items)
        })
    }

    fn recorded(&self, after: f64, before: f64) -> BoxFuture<'_, anyhow::Result<Vec<Recorded>>> {
        Box::pin(self.recorded_between(after, before))
    }

    fn zones(&self) -> BoxFuture<'_, anyhow::Result<Vec<Zone>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn media(
        &self,
        what: ReviewMedia,
        _range: Option<String>,
    ) -> BoxFuture<'_, anyhow::Result<MediaReply>> {
        Box::pin(self.play(what))
    }
}

fn same_range(a: f64, b: f64) -> bool {
    (a - b).abs() <= RANGE_EPSILON
}

impl Review {
    async fn recorded_between(&self, after: f64, before: f64) -> anyhow::Result<Vec<Recorded>> {
        let (recorded, _) = self.query_between(after, before).await?;
        Ok(recorded)
    }

    async fn query_between(
        &self,
        after: f64,
        before: f64,
    ) -> anyhow::Result<(Vec<Recorded>, Vec<ReviewItem>)> {
        if !(after.is_finite() && before.is_finite()) || before <= after {
            return Ok((Vec::new(), Vec::new()));
        }
        if let Some(hit) = self.cached_query(after, before).await {
            return Ok(hit);
        }
        let _guard = self.query.lock().await;
        if let Some(hit) = self.cached_query(after, before).await {
            return Ok(hit);
        }
        let (client, _notifications) =
            Dvrip::connect(&self.host, self.port, &self.user, &self.password).await?;
        let clock = camera_clock(&client).await?;
        *self.clock.lock().await = Some(clock);
        let object = client
            .instance("mediaFileFind.factory.create")
            .await?;
        let result = self
            .list_infos(&client, object, clock, after, before)
            .await;
        let _ = client
            .result_value("mediaFileFind.close", Json::Null, Some(object))
            .await;
        let _ = client
            .result_value("mediaFileFind.destroy", Json::Null, Some(object))
            .await;
        let infos = result?;
        let recorded = merge(
            infos
                .iter()
                .filter_map(|info| info.span(clock))
                .collect(),
        );
        let items = event_items(&infos, clock, after, before);
        *self.cache.lock().await = Some(QueryCache {
            after,
            before,
            recorded: recorded.clone(),
            items: items.clone(),
        });
        Ok((recorded, items))
    }

    async fn cached_query(
        &self,
        after: f64,
        before: f64,
    ) -> Option<(Vec<Recorded>, Vec<ReviewItem>)> {
        let cache = self.cache.lock().await;
        cache
            .as_ref()
            .filter(|cached| same_range(cached.after, after) && same_range(cached.before, before))
            .map(|cached| (cached.recorded.clone(), cached.items.clone()))
    }

    async fn list_infos(
        &self,
        client: &Dvrip,
        object: u32,
        clock: CameraClock,
        after: f64,
        before: f64,
    ) -> anyhow::Result<Vec<ClipInfo>> {
        let condition = json!({
            "condition": {
                "Channel": 0,
                "StartTime": clock.local_string(after),
                "EndTime": clock.local_string(before),
                "Types": ["dav"]
            }
        });
        if client
            .result_optional("mediaFileFind.findFile", condition, Some(object))
            .await?
            .is_none()
        {
            return Ok(Vec::new());
        }
        let mut infos = Vec::new();
        while infos.len() < MAX_CLIPS {
            let count = u32::try_from((MAX_CLIPS - infos.len()).min(PAGE)).unwrap_or(100);
            let Some(answer) = client
                .result_optional("mediaFileFind.findNextFile", json!({"count": count}), Some(object))
                .await?
            else {
                break;
            };
            let page = parse_infos(&answer);
            if page.is_empty() {
                break;
            }
            infos.extend(page);
        }
        Ok(infos)
    }

    async fn clock(&self) -> anyhow::Result<CameraClock> {
        if let Some(clock) = *self.clock.lock().await {
            return Ok(clock);
        }
        let (client, _notifications) =
            Dvrip::connect(&self.host, self.port, &self.user, &self.password).await?;
        let clock = camera_clock(&client).await?;
        *self.clock.lock().await = Some(clock);
        Ok(clock)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ClipInfo {
    start: String,
    end: Option<String>,
    duration: Option<f64>,
    flags: Vec<String>,
    events: Vec<String>,
}

impl ClipInfo {
    fn span(&self, clock: CameraClock) -> Option<(f64, f64)> {
        let start = clock.epoch_from_local(&self.start)?;
        let end = match &self.end {
            Some(end) => clock.epoch_from_local(end)?,
            None => start + self.duration?,
        };
        (end > start).then_some((start, end))
    }

    fn is_event(&self) -> bool {
        self.flags
            .iter()
            .any(|flag| flag.eq_ignore_ascii_case("event"))
            || !self.events.is_empty()
    }

    fn has_person(&self) -> bool {
        self.events.iter().any(|event| {
            PERSON_EVENTS
                .iter()
                .any(|person| event.eq_ignore_ascii_case(person))
        })
    }
}

fn parse_infos(answer: &Json) -> Vec<ClipInfo> {
    let infos = answer
        .get("infos")
        .or_else(|| answer.get("params").and_then(|params| params.get("infos")))
        .and_then(Json::as_array);
    let Some(infos) = infos else {
        return Vec::new();
    };
    infos
        .iter()
        .filter_map(|info| {
            Some(ClipInfo {
                start: info.get("StartTime")?.as_str()?.to_owned(),
                end: info
                    .get("EndTime")
                    .and_then(Json::as_str)
                    .map(str::to_owned),
                duration: info.get("Duration").and_then(Json::as_f64),
                flags: parse_names(info, "Flags"),
                events: parse_names(info, "Events"),
            })
        })
        .collect()
}

fn parse_names(info: &Json, key: &str) -> Vec<String> {
    info.get(key)
        .and_then(Json::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Json::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn event_items(
    infos: &[ClipInfo],
    clock: CameraClock,
    after: f64,
    before: f64,
) -> Vec<ReviewItem> {
    let mut items = Vec::new();
    for info in infos {
        if !info.is_event() {
            continue;
        }
        let Some((start, end)) = info.span(clock) else {
            continue;
        };
        if end <= after || start >= before {
            continue;
        }
        let start = start.round() as i64;
        let end = end.round() as i64;
        if end <= start || start < 0 {
            continue;
        }
        let person = info.has_person();
        let slug = if person { "person" } else { "motion" };
        let id = format!("imou-{start}-{end}-{slug}");
        items.push(ReviewItem {
            id: id.clone(),
            start: start as f64,
            end: Some(end as f64),
            severity: "detection".into(),
            labels: if person {
                vec!["person".into()]
            } else {
                Vec::new()
            },
            zones: Vec::new(),
            events: vec![id],
        });
    }
    items.sort_by(|a, b| b.start.total_cmp(&a.start));
    items
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EventId {
    start: i64,
    end: i64,
    slug: String,
}

impl EventId {
    fn parse(id: &str) -> anyhow::Result<Self> {
        let invalid = || anyhow::anyhow!(moli_i18n::tr!("pilotes.imou.evenement_invalide"));
        let rest = id.strip_prefix("imou-").ok_or_else(invalid)?;
        let mut parts = rest.split('-');
        let (Some(start), Some(end), Some(slug)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(invalid());
        };
        if parts.next().is_some()
            || !is_digits(start)
            || !is_digits(end)
            || (slug != "person" && slug != "motion")
        {
            return Err(invalid());
        }
        let start: i64 = start.parse().map_err(|_| invalid())?;
        let end: i64 = end.parse().map_err(|_| invalid())?;
        if end <= start {
            return Err(invalid());
        }
        Ok(Self {
            start,
            end,
            slug: slug.to_owned(),
        })
    }

    fn key(&self) -> String {
        format!("imou-{}-{}-{}", self.start, self.end, self.slug)
    }

    fn clip_range(&self) -> (f64, f64) {
        let start = self.start.saturating_sub(2).max(0);
        let mut end = self.end.saturating_add(2);
        if end.saturating_sub(start) > MAX_SPAN_SECS {
            end = start.saturating_add(MAX_SPAN_SECS);
        }
        (start as f64, end as f64)
    }

    fn frame_range(&self) -> (f64, f64) {
        let start = self.start as f64;
        let end = (start + EVENT_FRAME_SPAN).min(self.end as f64);
        (start, end)
    }
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

fn merge(mut spans: Vec<(f64, f64)>) -> Vec<Recorded> {
    spans.retain(|(start, end)| start.is_finite() && end.is_finite() && end > start);
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<Recorded> = Vec::new();
    for (start, end) in spans {
        match out.last_mut() {
            Some(last) if start <= last.end + GAP => last.end = last.end.max(end),
            _ => out.push(Recorded { start, end }),
        }
    }
    out
}

const TZ_OFFSETS_MIN: [i32; 33] = [
    0, 60, 120, 180, 210, 240, 270, 300, 330, 345, 360, 390, 420, 480, 540, 570, 600, 660, 720,
    780, -60, -120, -180, -210, -240, -300, -360, -420, -480, -540, -600, -660, -720,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DstRule {
    month: i64,
    week: i64,
    day: i64,
    hour: i64,
    minute: i64,
}

impl DstRule {
    fn from_json(value: &Json) -> Option<Self> {
        Some(Self {
            month: value.get("Month")?.as_i64()?,
            week: value.get("Week")?.as_i64()?,
            day: value.get("Day")?.as_i64()?,
            hour: value.get("Hour").and_then(Json::as_i64).unwrap_or(0),
            minute: value.get("Minute").and_then(Json::as_i64).unwrap_or(0),
        })
    }

    fn wall_seconds(self, year: i64) -> Option<i64> {
        if !(1..=12).contains(&self.month) {
            return None;
        }
        let days = days_in_month(year, self.month);
        let first = days_from_civil(year, self.month, 1);
        let day = if self.week == 0 {
            self.day.clamp(1, days)
        } else {
            let matches: Vec<i64> = (1..=days)
                .filter(|day| weekday_from_days(first + day - 1) == self.day)
                .collect();
            if self.week < 0 {
                *matches.last()?
            } else {
                let index = usize::try_from(self.week - 1).ok()?;
                *matches.get(index).or_else(|| matches.last())?
            }
        };
        Some(
            days_from_civil(year, self.month, day) * 86_400
                + self.hour * 3600
                + self.minute * 60,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DstRules {
    start: DstRule,
    end: DstRule,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CameraClock {
    offset_minutes: i32,
    dst: Option<DstRules>,
}

impl CameraClock {
    fn fixed(offset_minutes: i32) -> Self {
        Self {
            offset_minutes,
            dst: None,
        }
    }

    fn from_configs(ntp: &Json, locales: &Json) -> Option<Self> {
        let tz = ntp.get("TimeZone").and_then(Json::as_i64)?;
        let offset = *TZ_OFFSETS_MIN.get(usize::try_from(tz).ok()?)?;
        let dst = if locales
            .get("DSTEnable")
            .and_then(Json::as_bool)
            .unwrap_or(false)
        {
            Some(DstRules {
                start: DstRule::from_json(locales.get("DSTStart")?)?,
                end: DstRule::from_json(locales.get("DSTEnd")?)?,
            })
        } else {
            None
        };
        Some(Self {
            offset_minutes: offset,
            dst,
        })
    }

    fn dst_active(self, epoch: f64) -> bool {
        let Some(rules) = self.dst else {
            return false;
        };
        let std_wall = epoch.floor() as i64 + i64::from(self.offset_minutes) * 60;
        let (year, _, _) = civil_from_days(std_wall.div_euclid(86_400));
        let (Some(start), Some(end)) = (
            rules.start.wall_seconds(year),
            rules.end.wall_seconds(year),
        ) else {
            return false;
        };
        let end = end - 3600;
        if start < end {
            start <= std_wall && std_wall < end
        } else {
            !(end <= std_wall && std_wall < start)
        }
    }

    fn offset_at(self, epoch: f64) -> i32 {
        self.offset_minutes + i32::from(self.dst_active(epoch)) * 60
    }

    fn local_parts(self, epoch: f64) -> (i64, i64, i64, i64, i64, i64) {
        let wall = epoch.floor() as i64 + i64::from(self.offset_at(epoch)) * 60;
        let days = wall.div_euclid(86_400);
        let seconds = wall.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        (
            year,
            month,
            day,
            seconds / 3600,
            (seconds % 3600) / 60,
            seconds % 60,
        )
    }

    fn local_string(self, epoch: f64) -> String {
        let (year, month, day, hour, minute, second) = self.local_parts(epoch);
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
    }

    fn rtsp_time(self, epoch: f64) -> String {
        let (year, month, day, hour, minute, second) = self.local_parts(epoch);
        format!("{year:04}_{month:02}_{day:02}_{hour:02}_{minute:02}_{second:02}")
    }

    fn epoch_from_local(self, text: &str) -> Option<f64> {
        let wall = parse_wall(text)?;
        let standard_epoch = wall as f64 - f64::from(self.offset_minutes) * 60.0;
        let offset = self.offset_at(standard_epoch);
        Some((wall - i64::from(offset) * 60) as f64)
    }
}

fn parse_wall(text: &str) -> Option<i64> {
    let mut parts = text.trim().split_whitespace();
    let date = parts.next()?;
    let time = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let mut date = date.split('-');
    let year: i64 = date.next()?.parse().ok()?;
    let month: i64 = date.next()?.parse().ok()?;
    let day: i64 = date.next()?.parse().ok()?;
    if date.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut time = time.split(':');
    let hour: i64 = time.next()?.parse().ok()?;
    let minute: i64 = time.next()?.parse().ok()?;
    let second: i64 = time.next()?.parse().ok()?;
    if time.next().is_some() || !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        return None;
    }
    if !(0..60).contains(&second) {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    days_from_civil(next_year, next_month, 1) - days_from_civil(year, month, 1)
}

fn weekday_from_days(days: i64) -> i64 {
    (days + 4).rem_euclid(7)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era =
        year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month, day)
}

async fn camera_clock(client: &Dvrip) -> anyhow::Result<CameraClock> {
    let ntp = client.get_config("NTP").await.unwrap_or(Json::Null);
    let locales = client.get_config("Locales").await.unwrap_or(Json::Null);
    if let Some(clock) = CameraClock::from_configs(&ntp, &locales) {
        return Ok(clock);
    }
    let current = client
        .result_value("global.getCurrentTime", Json::Null, None)
        .await?;
    let text = current
        .get("time")
        .and_then(Json::as_str)
        .or_else(|| current.as_str())
        .ok_or_else(|| anyhow::anyhow!(moli_i18n::tr!("pilotes.imou.fuseau_inconnu")))?;
    let wall = parse_wall(text)
        .ok_or_else(|| anyhow::anyhow!(moli_i18n::tr!("pilotes.imou.fuseau_inconnu")))?;
    let now = moli_core::now_ms() as f64 / 1000.0;
    let offset = ((wall as f64 - now) / 60.0).round() as i32;
    Ok(CameraClock::fixed(offset))
}

impl Review {
    async fn play(&self, what: ReviewMedia) -> anyhow::Result<MediaReply> {
        match what {
            ReviewMedia::Recording { start, end, .. } => self.play_range(start, end).await,
            ReviewMedia::EventClip(id) => {
                let event = EventId::parse(&id)?;
                let (start, end) = event.clip_range();
                self.play_range(start, end).await
            }
            ReviewMedia::EventImage(id) | ReviewMedia::EventThumbnail(id) => {
                let event = EventId::parse(&id)?;
                self.event_image(&event).await
            }
        }
    }

    async fn play_range(&self, start: f64, end: f64) -> anyhow::Result<MediaReply> {
        if !(start.is_finite()
            && end.is_finite()
            && end > start
            && end - start <= MAX_SPAN)
        {
            bail!(moli_i18n::tr!("pilotes.imou.enregistrement_invalide"));
        }
        let permit = self
            .playback
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!(moli_i18n::tr!("pilotes.imou.enregistrement_invalide")))?;
        let clock = self.clock().await?;
        let url = playback_url(
            &self.host,
            &self.user,
            &self.password,
            &clock.rtsp_time(start),
            &clock.rtsp_time(end),
        );
        let args = ffmpeg_args(&url, end - start);
        let mut command = Command::new(&self.ffmpeg);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|_| {
            anyhow::anyhow!(moli_i18n::tr!(
                "pilotes.imou.ffmpeg_absent",
                ffmpeg = self.ffmpeg
            ))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            anyhow::anyhow!(moli_i18n::tr!(
                "pilotes.imou.ffmpeg_absent",
                ffmpeg = self.ffmpeg
            ))
        })?;
        let stderr = child.stderr.take();
        let (sender, receiver) = tokio::sync::mpsc::channel(8);
        let stderr_handle = std::thread::spawn(move || read_stderr(stderr));
        std::thread::spawn(move || pump(child, stdout, sender, stderr_handle, permit));
        let body = futures::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|item| (item, receiver))
        })
        .boxed();
        Ok(MediaReply {
            status: 200,
            headers: vec![("Content-Type".into(), "video/mp4".into())],
            body,
        })
    }

    async fn event_image(&self, event: &EventId) -> anyhow::Result<MediaReply> {
        let key = event.key();
        if let Some(bytes) = self.cached_image(&key).await {
            return Ok(jpeg_reply(bytes));
        }
        let permit = self
            .playback
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!(moli_i18n::tr!("pilotes.imou.image_evenement_indisponible")))?;
        if let Some(bytes) = self.cached_image(&key).await {
            drop(permit);
            return Ok(jpeg_reply(bytes));
        }
        let clock = self.clock().await?;
        let (start, end) = event.frame_range();
        let url = playback_url(
            &self.host,
            &self.user,
            &self.password,
            &clock.rtsp_time(start),
            &clock.rtsp_time(end),
        );
        let args = image_ffmpeg_args(&url);
        let ffmpeg = self.ffmpeg.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            extract_jpeg(&ffmpeg, &args)
        })
        .await
        .map_err(|_| anyhow::anyhow!(moli_i18n::tr!("pilotes.imou.image_evenement_indisponible")))??;
        let bytes = Arc::new(bytes);
        {
            let mut cache = self.images.lock().await;
            cache_image(&mut cache, key, Arc::clone(&bytes));
        }
        Ok(jpeg_reply(bytes))
    }

    async fn cached_image(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        self.images.lock().await.get(key).cloned()
    }
}

fn cache_image(
    cache: &mut HashMap<String, Arc<Vec<u8>>>,
    key: String,
    bytes: Arc<Vec<u8>>,
) {
    if cache.len() >= IMAGE_CACHE_MAX && !cache.contains_key(&key) {
        cache.clear();
    }
    cache.insert(key, bytes);
}

fn jpeg_reply(bytes: Arc<Vec<u8>>) -> MediaReply {
    let length = bytes.len();
    let body = futures::stream::once(async move {
        Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(bytes.as_slice()))
    })
    .boxed();
    MediaReply {
        status: 200,
        headers: vec![
            ("Content-Type".into(), "image/jpeg".into()),
            ("Content-Length".into(), length.to_string()),
        ],
        body,
    }
}

fn image_ffmpeg_args(url: &str) -> Vec<String> {
    vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-rtsp_transport".into(),
        "tcp".into(),
        "-i".into(),
        url.into(),
        "-frames:v".into(),
        "1".into(),
        "-f".into(),
        "image2pipe".into(),
        "-vcodec".into(),
        "mjpeg".into(),
        "pipe:1".into(),
    ]
}

fn valid_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && bytes.starts_with(&[0xFF, 0xD8])
        && bytes.ends_with(&[0xFF, 0xD9])
}

fn read_bounded(pipe: ChildStdout, limit: usize) -> (Vec<u8>, bool) {
    let mut reader = BufReader::new(pipe);
    let mut out = Vec::new();
    let mut buffer = vec![0u8; 16 * 1024];
    let mut too_large = false;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                if out.len() + count > limit {
                    too_large = true;
                } else {
                    out.extend_from_slice(&buffer[..count]);
                }
            }
        }
    }
    (out, too_large)
}

fn extract_jpeg(ffmpeg: &str, args: &[String]) -> anyhow::Result<Vec<u8>> {
    let mut command = Command::new(ffmpeg);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|_| {
        anyhow::anyhow!(moli_i18n::tr!(
            "pilotes.imou.ffmpeg_absent",
            ffmpeg = ffmpeg
        ))
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        anyhow::anyhow!(moli_i18n::tr!("pilotes.imou.image_evenement_indisponible"))
    })?;
    let stderr = child.stderr.take();
    let stderr_handle = std::thread::spawn(move || read_stderr(stderr));
    let stdout_handle = std::thread::spawn(move || read_bounded(stdout, MAX_IMAGE_BYTES));
    let deadline = Instant::now() + IMAGE_TIMEOUT;
    let mut status = None;
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(done)) => {
                status = Some(done);
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                tracing::warn!(error = %error, "imou ffmpeg wait failed");
                bail!(moli_i18n::tr!("pilotes.imou.image_evenement_indisponible"));
            }
        }
    }
    let (bytes, too_large) = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    if timed_out {
        bail!(moli_i18n::tr!("pilotes.imou.image_evenement_indisponible"));
    }
    if status.is_some_and(|status| !status.success()) {
        tracing::warn!(error = %sanitize_stderr(&stderr), "imou ffmpeg frame failed");
        bail!(moli_i18n::tr!("pilotes.imou.image_evenement_indisponible"));
    }
    if too_large || !valid_jpeg(&bytes) {
        tracing::warn!(bytes = bytes.len(), "imou event image is not a usable JPEG");
        bail!(moli_i18n::tr!("pilotes.imou.image_evenement_indisponible"));
    }
    Ok(bytes)
}

fn playback_url(
    host: &str,
    user: &str,
    password: &str,
    start: &str,
    end: &str,
) -> String {
    format!(
        "rtsp://{}:{}@{}:554/cam/playback?channel=1&subtype=0&starttime={start}&endtime={end}",
        live::encode(user),
        live::encode(password),
        host
    )
}

fn ffmpeg_args(url: &str, span: f64) -> Vec<String> {
    vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-rtsp_transport".into(),
        "tcp".into(),
        "-i".into(),
        url.into(),
        "-c".into(),
        "copy".into(),
        "-f".into(),
        "mp4".into(),
        "-movflags".into(),
        "frag_keyframe+empty_moov+default_base_moof".into(),
        "-t".into(),
        format!("{:.3}", span + 2.0),
        "pipe:1".into(),
    ]
}

fn read_stderr(pipe: Option<ChildStderr>) -> String {
    let Some(mut pipe) = pipe else {
        return String::new();
    };
    let mut out = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = STDERR_MAX.saturating_sub(out.len());
                if room > 0 {
                    out.extend_from_slice(&buffer[..n.min(room)]);
                }
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn pump(
    mut child: Child,
    stdout: ChildStdout,
    sender: tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    stderr: std::thread::JoinHandle<String>,
    permit: OwnedSemaphorePermit,
) {
    let _permit = permit;
    let mut reader = BufReader::new(stdout);
    let mut buffer = vec![0u8; CHUNK];
    let mut reaped = false;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                if sender
                    .blocking_send(Ok(Bytes::copy_from_slice(&buffer[..n])))
                    .is_err()
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    reaped = true;
                    break;
                }
            }
            Err(error) => {
                let _ = sender.blocking_send(Err(error));
                let _ = child.kill();
                let _ = child.wait();
                reaped = true;
                break;
            }
        }
    }
    let mut success = true;
    if !reaped {
        match child.wait() {
            Ok(status) => success = status.success(),
            Err(error) => {
                tracing::warn!(error = %error, "imou ffmpeg wait failed");
                success = false;
            }
        }
    }
    let stderr = stderr.join().unwrap_or_default();
    if !reaped && !success {
        tracing::warn!(error = %sanitize_stderr(&stderr), "imou ffmpeg failed");
    }
}

fn sanitize_stderr(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(position) = rest.find("rtsp://") {
        out.push_str(&rest[..position]);
        out.push_str("<rtsp-url>");
        rest = &rest[position + 7..];
        let end = rest
            .find(|c: char| c.is_whitespace())
            .unwrap_or(rest.len());
        rest = &rest[end..];
    }
    out.push_str(rest);
    out.trim().chars().take(1000).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infos_are_parsed_with_duration_fallback() {
        let answer = json!({
            "params": {
                "found": 2,
                "infos": [
                    {
                        "StartTime": "2026-12-08 00:09:53",
                        "EndTime": "2026-12-08 00:10:35",
                        "Duration": 42
                    },
                    {
                        "StartTime": "2026-12-08 01:00:00",
                        "Duration": 300
                    }
                ]
            }
        });
        let infos = parse_infos(&answer);
        assert_eq!(infos.len(), 2);
        let clock = CameraClock::fixed(0);
        let first = infos[0].span(clock).unwrap();
        assert_eq!(first.1 - first.0, 42.0);
        let second = infos[1].span(clock).unwrap();
        assert_eq!(second.1 - second.0, 300.0);
        assert!(parse_infos(&json!({})).is_empty());
    }

    #[test]
    fn clips_merge_when_close_and_sort_by_start() {
        let merged = merge(vec![
            (30.0, 40.0),
            (0.0, 10.0),
            (10.5, 20.0),
            (20.8, 30.0),
            (100.0, 110.0),
            (120.0, 120.0),
        ]);
        assert_eq!(
            merged,
            vec![
                Recorded {
                    start: 0.0,
                    end: 40.0
                },
                Recorded {
                    start: 100.0,
                    end: 110.0
                }
            ]
        );
    }

    #[test]
    fn camera_local_time_and_unix_conversion() {
        let epoch =
            days_from_civil(2026, 12, 17) as f64 * 86_400.0 + 12.0 * 3600.0 + 34.0 * 60.0 + 56.0;
        let dhaka = CameraClock::fixed(360);
        assert_eq!(dhaka.local_string(epoch), "2026-12-17 18:34:56");
        assert_eq!(dhaka.rtsp_time(epoch), "2026_12_17_18_34_56");
        assert_eq!(
            dhaka.epoch_from_local("2026-12-17 18:34:56"),
            Some(epoch)
        );
        let utc = CameraClock::fixed(0);
        assert_eq!(utc.local_string(epoch), "2026-12-17 12:34:56");
        assert_eq!(utc.epoch_from_local("2026-12-17 12:34:56"), Some(epoch));
        assert!(parse_wall("not a time").is_none());
    }

    #[test]
    fn daylight_saving_rules_shift_the_local_clock() {
        let rules = DstRules {
            start: DstRule {
                month: 3,
                week: -1,
                day: 0,
                hour: 2,
                minute: 0,
            },
            end: DstRule {
                month: 10,
                week: -1,
                day: 0,
                hour: 3,
                minute: 0,
            },
        };
        let clock = CameraClock {
            offset_minutes: 60,
            dst: Some(rules),
        };
        let july = days_from_civil(2026, 7, 1) as f64 * 86_400.0 + 12.0 * 3600.0;
        let january = days_from_civil(2026, 1, 1) as f64 * 86_400.0 + 12.0 * 3600.0;
        assert_eq!(clock.local_string(july), "2026-07-01 14:00:00");
        assert_eq!(clock.local_string(january), "2026-01-01 13:00:00");
        assert_eq!(
            clock.epoch_from_local("2026-07-01 14:00:00"),
            Some(july)
        );
    }

    #[test]
    fn playback_url_encodes_credentials_and_camera_times() {
        let url = playback_url(
            "192.168.1.20",
            "admin",
            "p@ss word",
            "2026_12_17_18_34_56",
            "2026_12_17_18_44_56",
        );
        assert_eq!(
            url,
            "rtsp://admin:p%40ss%20word@192.168.1.20:554/cam/playback?channel=1&subtype=0&starttime=2026_12_17_18_34_56&endtime=2026_12_17_18_44_56"
        );
    }

    #[test]
    fn ffmpeg_arguments_copy_into_fragmented_mp4() {
        let url = "rtsp://admin:secret@192.168.1.20:554/cam/playback?x=1";
        let args = ffmpeg_args(url, 600.0);
        assert!(args.windows(2).any(|pair| pair == ["-rtsp_transport", "tcp"]));
        assert!(args.windows(2).any(|pair| pair == ["-c", "copy"]));
        assert!(args.windows(2).any(|pair| pair == ["-f", "mp4"]));
        assert!(args.windows(2).any(|pair| {
            pair[0] == "-movflags"
                && pair[1] == "frag_keyframe+empty_moov+default_base_moof"
        }));
        assert!(args.windows(2).any(|pair| pair == ["-t", "602.000"]));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
    }

    #[test]
    fn ffmpeg_errors_never_show_the_rtsp_url() {
        let clean = sanitize_stderr(
            "error opening rtsp://admin:secret@192.168.1.20:554/cam/playback?x=1: 401",
        );
        assert!(!clean.contains("secret"), "{clean}");
        assert!(!clean.contains("rtsp://"), "{clean}");
        assert!(clean.contains("<rtsp-url>"), "{clean}");
    }

    #[test]
    fn infos_capture_flags_and_events() {
        let answer = json!({
            "params": {
                "found": 4,
                "infos": [
                    {
                        "StartTime": "2026-12-17 17:34:53",
                        "EndTime": "2026-12-17 17:35:50",
                        "Duration": 57,
                        "Flags": ["Event"],
                        "Events": ["VideoMotion"],
                        "VideoStream": "Extra1"
                    },
                    {
                        "StartTime": "2026-12-17 18:00:00",
                        "Duration": 300,
                        "Flags": ["Timing"],
                        "Events": null
                    },
                    {
                        "StartTime": "2026-12-17 19:00:00",
                        "Duration": 300
                    },
                    {
                        "StartTime": "2026-12-17 20:00:00",
                        "Duration": 300,
                        "Flags": null,
                        "Events": []
                    }
                ]
            }
        });
        let infos = parse_infos(&answer);
        assert_eq!(infos.len(), 4);
        assert_eq!(infos[0].flags, vec!["Event"]);
        assert_eq!(infos[0].events, vec!["VideoMotion"]);
        assert!(infos[0].is_event());
        assert!(!infos[0].has_person());
        assert_eq!(infos[1].flags, vec!["Timing"]);
        assert!(infos[1].events.is_empty());
        assert!(!infos[1].is_event());
        assert!(infos[2].flags.is_empty());
        assert!(infos[2].events.is_empty());
        assert!(!infos[2].is_event());
        assert!(infos[3].flags.is_empty());
        assert!(infos[3].events.is_empty());
        assert!(!infos[3].is_event());
    }

    fn clip(start: &str, end: &str, flags: &[&str], events: &[&str]) -> ClipInfo {
        ClipInfo {
            start: start.into(),
            end: Some(end.into()),
            duration: None,
            flags: flags.iter().map(|value| (*value).into()).collect(),
            events: events.iter().map(|value| (*value).into()).collect(),
        }
    }

    #[test]
    fn event_clips_become_review_items_newest_first() {
        let clock = CameraClock::fixed(0);
        let base = clock
            .epoch_from_local("2026-12-17 17:00:00")
            .unwrap();
        let infos = vec![
            clip(
                "2026-12-17 17:00:00",
                "2026-12-17 17:00:30",
                &["Event"],
                &["SmartMotionHuman"],
            ),
            clip(
                "2026-12-17 17:10:00",
                "2026-12-17 17:10:57",
                &["Event"],
                &["VideoMotion"],
            ),
            clip(
                "2026-12-17 17:20:00",
                "2026-12-17 17:20:10",
                &["Event"],
                &[],
            ),
            clip(
                "2026-12-17 17:30:00",
                "2026-12-17 17:31:00",
                &["Timing"],
                &[],
            ),
            clip(
                "2026-12-17 17:40:00",
                "2026-12-17 17:40:10",
                &["Timing"],
                &["VideoMotion"],
            ),
        ];
        let items = event_items(&infos, clock, base, base + 3600.0);
        assert_eq!(items.len(), 4);
        let ids: Vec<String> = items.iter().map(|item| item.id.clone()).collect();
        let motion_start = base + 600.0;
        let motion_end = motion_start + 57.0;
        let person_start = base;
        let person_end = base + 30.0;
        let flag_only_start = base + 1200.0;
        let flag_only_end = base + 1210.0;
        let events_only_start = base + 2400.0;
        let events_only_end = base + 2410.0;
        assert_eq!(
            ids,
            vec![
                format!(
                    "imou-{}-{}-motion",
                    events_only_start as i64, events_only_end as i64
                ),
                format!(
                    "imou-{}-{}-motion",
                    flag_only_start as i64, flag_only_end as i64
                ),
                format!(
                    "imou-{}-{}-motion",
                    motion_start as i64, motion_end as i64
                ),
                format!(
                    "imou-{}-{}-person",
                    person_start as i64, person_end as i64
                ),
            ]
        );
        assert_eq!(items[0].labels, Vec::<String>::new());
        assert_eq!(items[1].labels, Vec::<String>::new());
        assert_eq!(items[2].labels, Vec::<String>::new());
        assert_eq!(items[3].labels, vec!["person"]);
        for item in &items {
            assert_eq!(item.severity, "detection");
            assert!(item.zones.is_empty());
            assert_eq!(item.events, vec![item.id.clone()]);
        }
        let motion = &items[2];
        assert_eq!(motion.start, motion_start);
        assert_eq!(motion.end, Some(motion_end));
    }

    #[test]
    fn event_items_filter_to_requested_range_and_continuous_clips() {
        let clock = CameraClock::fixed(0);
        let base = clock
            .epoch_from_local("2026-12-17 17:00:00")
            .unwrap();
        let infos = vec![
            clip(
                "2026-12-17 17:00:00",
                "2026-12-17 17:00:30",
                &["Event"],
                &["SmartMotionPerson"],
            ),
            clip(
                "2026-12-17 17:10:00",
                "2026-12-17 17:10:57",
                &["Event"],
                &["HumanDetection"],
            ),
            clip(
                "2026-12-17 17:20:00",
                "2026-12-17 17:21:00",
                &["Timing"],
                &[],
            ),
        ];
        let items = event_items(&infos, clock, base + 300.0, base + 900.0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].labels, vec!["person"]);
        assert!(items[0].id.ends_with("-person"));
        assert!(event_items(&infos, clock, base + 2000.0, base + 2500.0).is_empty());
    }

    #[test]
    fn event_id_roundtrip_and_validation() {
        let event = EventId::parse("imou-1765994093-1765994150-person").unwrap();
        assert_eq!(event.start, 1_765_994_093);
        assert_eq!(event.end, 1_765_994_150);
        assert_eq!(event.slug, "person");
        assert_eq!(event.key(), "imou-1765994093-1765994150-person");
        assert_eq!(event.clip_range(), (1_765_994_091.0, 1_765_994_152.0));
        assert_eq!(
            EventId::parse("imou-100-160-motion").unwrap().clip_range(),
            (98.0, 162.0)
        );
        assert_eq!(
            EventId::parse("imou-0-3600-motion").unwrap().clip_range(),
            (0.0, 3600.0)
        );
        assert_eq!(
            EventId::parse("imou-100-160-motion").unwrap().frame_range(),
            (100.0, 105.0)
        );
        assert_eq!(
            EventId::parse("imou-100-102-motion").unwrap().frame_range(),
            (100.0, 102.0)
        );
        for bad in [
            "",
            "imou-100-160",
            "imou-100-160-other",
            "imou-160-100-motion",
            "imou-a-b-motion",
            "x-100-160-motion",
            "imou-100-160-motion-extra",
            "imou--1-160-motion",
            "imou-100--160-motion",
            "imou-100-160-car",
            "imou-100-160-motion ",
        ] {
            let error = EventId::parse(bad).unwrap_err().to_string();
            assert_eq!(error, moli_i18n::tr!("pilotes.imou.evenement_invalide"));
        }
    }

    #[test]
    fn jpeg_signature_and_image_arguments() {
        assert!(valid_jpeg(&[0xFF, 0xD8, 0x00, 0xFF, 0xD9]));
        assert!(!valid_jpeg(&[0xFF, 0xD8]));
        assert!(!valid_jpeg(&[0xFF, 0xD8, 0xFF, 0x00]));
        assert!(!valid_jpeg(&[0x00, 0xD8, 0x00, 0xFF, 0xD9]));
        assert!(!valid_jpeg(b""));
        let url = "rtsp://admin:secret@192.168.1.20:554/cam/playback?x=1";
        let args = image_ffmpeg_args(url);
        assert!(!args.windows(2).any(|pair| pair == ["-c", "copy"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-frames:v", "1"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-f", "image2pipe"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-vcodec", "mjpeg"])
        );
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
    }

    #[test]
    fn image_cache_clears_when_full() {
        let mut cache = HashMap::new();
        for index in 0..IMAGE_CACHE_MAX {
            cache_image(
                &mut cache,
                format!("k{index}"),
                Arc::new(vec![index as u8]),
            );
        }
        assert_eq!(cache.len(), IMAGE_CACHE_MAX);
        cache_image(&mut cache, "fresh".into(), Arc::new(vec![0xFF, 0xD8]));
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key("fresh"));
    }

    #[tokio::test]
    async fn playback_refuses_bad_event_ids_and_spans() {
        let review = Review::new(
            "192.168.1.20".into(),
            37777,
            "admin".into(),
            "secret-pass".into(),
            "ffmpeg".into(),
        );
        let debug = format!("{review:?}");
        assert!(!debug.contains("secret-pass"), "{debug}");
        for media in [
            ReviewMedia::EventClip("e1".into()),
            ReviewMedia::EventImage("e1".into()),
            ReviewMedia::EventThumbnail("imou-10-5-motion".into()),
        ] {
            let error = review
                .media(media, None)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(error, moli_i18n::tr!("pilotes.imou.evenement_invalide"));
        }
        let error = review
            .media(
                ReviewMedia::Recording {
                    start: 100.0,
                    end: 100.0,
                    h264: false,
                },
                None,
            )
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, moli_i18n::tr!("pilotes.imou.enregistrement_invalide"));
        let error = review
            .media(
                ReviewMedia::Recording {
                    start: 0.0,
                    end: 3601.0,
                    h264: false,
                },
                None,
            )
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, moli_i18n::tr!("pilotes.imou.enregistrement_invalide"));
    }
}


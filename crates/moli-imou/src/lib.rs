//! Imou cameras (IPC-S6D-3M0WEB / Bulb Cam 2C, firmware 2.802): DVRIP
//! identity, unsolicited motion/person events, the spotlight recipe, and
//! ONVIF HTTP snapshots.
//!
//! Credentials come from the encrypted secret store (`username`,
//! `password`) and never appear in `Debug`, logs or errors. The camera
//! accepts one connection at a time and dislikes bursts: the driver keeps
//! one DVRIP session open, sends a keepalive every 30 s, and reconnects
//! with backoff when the connection or a keepalive fails.

mod dvrip;
mod events;
mod lighting;
mod live;
mod onvif;
mod review;

use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use moli_core::{Access, Device, DeviceId, Kind, PointSpec, Semantic, Value};
use moli_runtime::media::{Image, SnapshotSource};
use moli_runtime::{BoxFuture, CommandRequest, Driver, DriverCtx};
use serde::Deserialize;
use serde_json::{Value as Json, json};
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior};

const USERNAME: &str = "username";
const PASSWORD: &str = "password";
const KEEPALIVE: Duration = Duration::from_secs(30);
const SPOTLIGHT_PRIME_DELAY: Duration = Duration::from_millis(250);
const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
const HEALTHY_RUN: Duration = Duration::from_secs(30);
const STATE_KEYS: [&str; 3] = ["spotlight", "motion", "person"];

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_snapshot_port")]
    pub snapshot_port: u16,
    #[serde(default)]
    pub name: Option<String>,
    /// Name of this camera's stream on the go2rtc sidecar: enables live WebRTC.
    #[serde(default)]
    pub live_stream: Option<String>,
    #[serde(default = "default_go2rtc_host")]
    pub go2rtc_host: String,
    #[serde(default = "default_go2rtc_port")]
    pub go2rtc_port: u16,
    #[serde(default = "default_ffmpeg")]
    pub ffmpeg: String,
}

fn default_port() -> u16 {
    37777
}

fn default_snapshot_port() -> u16 {
    80
}

fn default_go2rtc_host() -> String {
    "127.0.0.1".into()
}

fn default_go2rtc_port() -> u16 {
    1984
}

fn default_ffmpeg() -> String {
    "ffmpeg".into()
}

#[derive(Debug)]
pub struct Imou {
    config: Config,
}

impl Imou {
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self { config }
    }
}

impl Driver for Imou {
    fn kind(&self) -> &'static str {
        "imou"
    }

    fn run<'a>(&'a self, ctx: &'a mut DriverCtx) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(run(&self.config, ctx))
    }
}

#[derive(Clone)]
struct Credentials {
    user: String,
    password: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials(<redacted>)")
    }
}

#[derive(Clone, Debug)]
struct Identity {
    serial: String,
    model: Option<String>,
    version: Option<String>,
}

fn text_field(object: &Json, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(Json::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

fn identity_from_info(info: &Json, definition: Option<&Json>, host: &str) -> Identity {
    let serial = text_field(
        info,
        &[
            "serialNumber",
            "SerialNo",
            "SerialNumber",
            "serialNo",
            "serial",
            "SN",
        ],
    )
    .unwrap_or_else(|| host.to_owned());
    let model_from_definition = definition.and_then(|value| {
        value
            .get("definition")
            .and_then(|definition| text_field(definition, &["Device", "device"]))
            .or_else(|| text_field(value, &["Device", "device"]))
    });
    let model = text_field(info, &["deviceType", "DeviceType", "type"]).or(model_from_definition);
    let version = text_field(info, &["Version", "version", "SoftwareVersion"]);
    Identity {
        serial,
        model,
        version,
    }
}

fn software_version(params: &Json) -> Option<String> {
    let params = params.get("params").unwrap_or(params);
    match params.get("version")? {
        Json::String(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        }
        value => text_field(value, &["Version", "version", "SoftwareVersion"]),
    }
}

fn points() -> Vec<PointSpec> {
    let point = |key: &str, label: &str, write: bool, semantic: Semantic| PointSpec {
        key: key.into(),
        label: label.into(),
        kind: Kind::Binary,
        access: Access { read: true, write },
        unit: None,
        semantic,
    };
    vec![
        point(
            "spotlight",
            &moli_i18n::tr!("pilotes.imou.spotlight"),
            true,
            Semantic::OnOff,
        ),
        point(
            events::POINTS[0].0,
            &moli_i18n::tr!(events::POINTS[0].1),
            false,
            Semantic::Occupancy,
        ),
        point(
            events::POINTS[1].0,
            &moli_i18n::tr!(events::POINTS[1].1),
            false,
            Semantic::Occupancy,
        ),
    ]
}

fn camera_device(
    ctx: &DriverCtx,
    config: &Config,
    id: &DeviceId,
    model: &str,
    version: Option<&str>,
) -> Device {
    let name = config
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map_or_else(|| moli_i18n::tr!("pilotes.imou.camera"), str::to_owned);
    Device {
        id: id.clone(),
        instance: ctx.instance().clone(),
        native_name: name.into(),
        manufacturer: Some("Imou".into()),
        model: Some(model.into()),
        description: version.map(Into::into),
        native_room: None,
        members: Vec::new(),
        points: points(),
    }
}

struct CameraImages {
    host: String,
    port: u16,
    credentials: Credentials,
}

impl std::fmt::Debug for CameraImages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraImages")
            .field("host", &self.host)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl SnapshotSource for CameraImages {
    fn snapshot(&self) -> BoxFuture<'_, anyhow::Result<Image>> {
        Box::pin(onvif::snapshot(
            &self.host,
            self.port,
            &self.credentials.user,
            &self.credentials.password,
        ))
    }
}

async fn load_credentials(ctx: &mut DriverCtx) -> Option<Credentials> {
    let (Some(user), Some(password)) = (ctx.secret(USERNAME), ctx.secret(PASSWORD)) else {
        ctx.wait_for(moli_i18n::tr!(
            "pilotes.imou.identifiants_manquants",
            instance = ctx.instance(),
            username = USERNAME,
            password = PASSWORD
        ));
        ctx.cancelled().await;
        return None;
    };
    Some(Credentials { user, password })
}

async fn run(config: &Config, ctx: &mut DriverCtx) -> anyhow::Result<()> {
    let Some(credentials) = load_credentials(ctx).await else {
        return Ok(());
    };
    let mut backoff = BACKOFF_MIN;
    let mut wait = Duration::ZERO;
    let mut known: Option<DeviceId> = None;
    loop {
        if !wait.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = ctx.cancelled() => return Ok(()),
            }
        }
        let started = Instant::now();
        match serve_once(ctx, config, &credentials, &mut known).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                if let Some(id) = &known {
                    unavailable(ctx, id);
                }
                if started.elapsed() >= HEALTHY_RUN {
                    backoff = BACKOFF_MIN;
                }
                tracing::warn!(
                    instance = %ctx.instance(),
                    error = %format!("{e:#}"),
                    retry_in = ?backoff,
                    "imou camera unreachable"
                );
                wait = backoff;
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
        }
    }
}

async fn serve_once(
    ctx: &mut DriverCtx,
    config: &Config,
    credentials: &Credentials,
    known: &mut Option<DeviceId>,
) -> anyhow::Result<()> {
    let (client, mut notifications) = dvrip::Dvrip::connect(
        &config.host,
        config.port,
        &credentials.user,
        &credentials.password,
    )
    .await?;
    let system = client
        .result_value("magicBox.getSystemInfoNew", Json::Null, None)
        .await?;
    let info = system.get("info").cloned().unwrap_or(system);
    let mut identity = identity_from_info(&info, None, &config.host);
    if let Ok(software) = client
        .result_value("magicBox.getSoftwareVersion", Json::Null, None)
        .await
        && let Some(version) = software_version(&software)
    {
        identity.version = Some(version);
    }
    if identity.model.is_none()
        && let Ok(definition) = client
            .result_value("magicBox.getProductDefinition", Json::Null, None)
            .await
    {
        identity = identity_from_info(&info, Some(&definition), &config.host);
    }
    let model = identity
        .model
        .clone()
        .unwrap_or_else(|| "Imou".to_owned());
    let id = ctx.device_id(&identity.serial);
    ctx.upsert_device(camera_device(
        ctx,
        config,
        &id,
        &model,
        identity.version.as_deref(),
    ));
    ctx.provide_snapshots(
        &id,
        Arc::new(CameraImages {
            host: config.host.clone(),
            port: config.snapshot_port,
            credentials: credentials.clone(),
        }),
    );
    if let Some(stream) = &config.live_stream {
        ctx.provide_live(
            &id,
            Arc::new(live::Stream {
                host: config.go2rtc_host.clone(),
                port: config.go2rtc_port,
                name: stream.clone(),
            }),
        );
    }
    ctx.provide_review(
        &id,
        Arc::new(review::Review::new(
            config.host.clone(),
            config.port,
            credentials.user.clone(),
            credentials.password.clone(),
            config.ffmpeg.clone(),
        )),
    );
    ctx.set_availability(&id, true);
    for key in STATE_KEYS {
        ctx.set_state(&id, key, Value::Null);
    }
    *known = Some(id.clone());
    let event_object = attach_events(ctx, &client).await;
    ctx.ready();
    tracing::info!(instance = %ctx.instance(), device = %id, "imou camera loaded");

    let mut keepalive = tokio::time::interval_at(Instant::now() + KEEPALIVE, KEEPALIVE);
    keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let closed = client.closed_receiver();
    loop {
        tokio::select! {
            command = ctx.next_command() => match command {
                Some(command) => {
                    let result = handle_command(ctx, &client, &id, &command).await;
                    command.reply(result);
                }
                None => {
                    detach_events(&client, event_object).await;
                    client.logout().await;
                    unavailable(ctx, &id);
                    return Ok(());
                }
            },
            note = notifications.recv() => match note {
                Some(note) => apply_notification(ctx, &id, &note),
                None => bail!(moli_i18n::tr!("pilotes.imou.connexion_perdue")),
            },
            () = connection_closed(closed.clone()) => {
                bail!(moli_i18n::tr!("pilotes.imou.connexion_perdue"));
            }
            _ = keepalive.tick() => client.keepalive().await?,
        }
    }
}

async fn connection_closed(mut closed: watch::Receiver<bool>) {
    let _ = closed.wait_for(|closed| *closed).await;
}

async fn attach_events(ctx: &DriverCtx, client: &dvrip::Dvrip) -> Option<u32> {
    let object = match client.instance("eventManager.factory.instance").await {
        Ok(object) => object,
        Err(e) => {
            tracing::debug!(
                instance = %ctx.instance(),
                error = %format!("{e:#}"),
                "imou event manager unavailable"
            );
            return None;
        }
    };
    match client
        .result_value("eventManager.attach", json!({"codes": ["All"]}), Some(object))
        .await
    {
        Ok(_) => {
            tracing::debug!(instance = %ctx.instance(), object, "imou events attached");
            Some(object)
        }
        Err(e) => {
            tracing::warn!(
                instance = %ctx.instance(),
                error = %format!("{e:#}"),
                "imou event subscription refused"
            );
            None
        }
    }
}

async fn detach_events(client: &dvrip::Dvrip, object: Option<u32>) {
    if let Some(object) = object {
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            client.result_value(
                "eventManager.detach",
                json!({"codes": ["All"]}),
                Some(object),
            ),
        )
        .await;
    }
}

async fn handle_command(
    ctx: &DriverCtx,
    client: &dvrip::Dvrip,
    device: &DeviceId,
    command: &CommandRequest,
) -> Result<(), String> {
    if &*command.key != "spotlight" {
        return Err(moli_i18n::tr!(
            "pilotes.imou.cle_inconnue",
            key = &*command.key
        ));
    }
    let on = match &command.value {
        Value::Bool(on) => *on,
        _ => return Err(moli_i18n::tr!("pilotes.imou.valeur_inattendue")),
    };
    set_spotlight(client, on)
        .await
        .map_err(|e| format!("{e:#}"))?;
    ctx.set_state(device, "spotlight", Value::Bool(on));
    Ok(())
}

async fn set_spotlight(client: &dvrip::Dvrip, on: bool) -> anyhow::Result<()> {
    if on {
        let mut table = client.get_config("Lighting_V2").await?;
        if lighting::prime_white_light(&mut table)? {
            client.set_config("Lighting_V2", table).await?;
            tokio::time::sleep(SPOTLIGHT_PRIME_DELAY).await;
        }
    }
    client
        .affirm("CoaxialControlIO.control", lighting::coaxial_payload(on), None)
        .await
}

fn apply_notification(ctx: &DriverCtx, device: &DeviceId, notification: &Json) {
    for event in events::event_updates(notification) {
        tracing::debug!(
            device = %device,
            key = event.key,
            active = event.active,
            locale_time = event.locale_time.as_deref(),
            "imou event"
        );
        ctx.set_state(device, event.key, Value::Bool(event.active));
    }
}

fn unavailable(ctx: &DriverCtx, device: &DeviceId) {
    ctx.set_availability(device, false);
    for key in STATE_KEYS {
        ctx.set_state(device, key, Value::Null);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use moli_core::{DriverStatus, InstanceId};
    use moli_runtime::{Hub, HubOptions, spawn_driver};
    use tokio_util::sync::CancellationToken;

    use super::*;

    #[test]
    fn config_defaults_and_strict_fields() {
        let config: Config = serde_json::from_str(r#"{"host": "192.168.1.20"}"#).unwrap();
        assert_eq!(config.port, 37777);
        assert_eq!(config.snapshot_port, 80);
        assert!(config.name.is_none());
        assert!(config.live_stream.is_none());
        assert_eq!(config.go2rtc_host, "127.0.0.1");
        assert_eq!(config.go2rtc_port, 1984);
        assert_eq!(config.ffmpeg, "ffmpeg");
        let named: Config = serde_json::from_str(
            r#"{"host": "192.168.1.20", "port": 37778, "snapshot_port": 8080, "name": "Cour", "live_stream": "jardin", "go2rtc_host": "192.168.1.30", "go2rtc_port": 1985, "ffmpeg": "/usr/bin/ffmpeg"}"#,
        )
        .unwrap();
        assert_eq!(named.port, 37778);
        assert_eq!(named.snapshot_port, 8080);
        assert_eq!(named.name.as_deref(), Some("Cour"));
        assert_eq!(named.live_stream.as_deref(), Some("jardin"));
        assert_eq!(named.go2rtc_host, "192.168.1.30");
        assert_eq!(named.go2rtc_port, 1985);
        assert_eq!(named.ffmpeg, "/usr/bin/ffmpeg");
        assert!(serde_json::from_str::<Config>(r#"{"host": "x", "extra": 1}"#).is_err());
    }

    #[test]
    fn identity_falls_back_to_product_definition_or_host() {
        let info = json!({
            "serialNumber": "TEST123456",
            "deviceType": "IPC-S6D-3M0WEB",
            "version": "2.802.0000000.1.R"
        });
        let identity = identity_from_info(&info, None, "192.168.1.20");
        assert_eq!(identity.serial, "TEST123456");
        assert_eq!(identity.model.as_deref(), Some("IPC-S6D-3M0WEB"));
        assert_eq!(identity.version.as_deref(), Some("2.802.0000000.1.R"));
        assert_eq!(
            software_version(&json!({"version": "2.802.0000000.1.R"})).as_deref(),
            Some("2.802.0000000.1.R")
        );
        assert_eq!(
            software_version(&json!({"params": {"version": {"Version": "2.800.0000000.18.R"}}}))
                .as_deref(),
            Some("2.800.0000000.18.R")
        );

        let bare = identity_from_info(&json!({}), None, "192.168.1.20");
        assert_eq!(bare.serial, "192.168.1.20");
        assert!(bare.model.is_none());

        let definition = json!({"definition": {"Device": "IPC-GS6DP-3M0WEB-imou"}});
        let with_definition =
            identity_from_info(&json!({"SerialNo": "X"}), Some(&definition), "h");
        assert_eq!(
            with_definition.model.as_deref(),
            Some("IPC-GS6DP-3M0WEB-imou")
        );
    }

    #[test]
    fn points_expose_spotlight_and_detection() {
        let points = points();
        let spotlight = points.iter().find(|p| &*p.key == "spotlight").unwrap();
        assert!(spotlight.access.read && spotlight.access.write);
        assert_eq!(spotlight.kind, Kind::Binary);
        assert_eq!(spotlight.semantic, Semantic::OnOff);
        for key in ["motion", "person"] {
            let point = points.iter().find(|p| &*p.key == key).unwrap();
            assert!(point.access.read && !point.access.write);
            assert_eq!(point.kind, Kind::Binary);
            assert_eq!(point.semantic, Semantic::Occupancy);
        }
    }

    #[test]
    fn credentials_and_snapshot_source_are_redacted_in_debug() {
        let credentials = Credentials {
            user: "admin".into(),
            password: "Password".into(),
        };
        let debug = format!("{credentials:?}");
        assert!(!debug.contains("admin"));
        assert!(!debug.contains("Password"));
        let images = CameraImages {
            host: "192.168.1.20".into(),
            port: 80,
            credentials,
        };
        let debug = format!("{images:?}");
        assert!(!debug.contains("Password"));
    }

    #[tokio::test]
    async fn missing_credentials_wait_for_a_human() {
        let hub = Hub::new(HubOptions::default()).unwrap();
        let instance = InstanceId::from("imou");
        let cancel = CancellationToken::new();
        spawn_driver(
            &hub,
            instance.clone(),
            Arc::new(Imou::new(Config {
                host: "192.168.1.20".into(),
                port: default_port(),
                snapshot_port: default_snapshot_port(),
                name: None,
                live_stream: None,
                go2rtc_host: default_go2rtc_host(),
                go2rtc_port: default_go2rtc_port(),
                ffmpeg: default_ffmpeg(),
            })),
            cancel.clone(),
        );
        let mut waiting = None;
        for _ in 0..500 {
            let status = hub
                .snapshot()
                .drivers
                .into_iter()
                .find(|driver| driver.instance == instance)
                .map(|driver| driver.status);
            if let Some(DriverStatus::Waiting { reason }) = status {
                waiting = Some(reason);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
        let reason = waiting.expect("a person is asked");
        assert!(
            reason.contains("moli-os secrets set imou username"),
            "{reason}"
        );
        assert!(reason.contains("password"), "{reason}");
    }
}

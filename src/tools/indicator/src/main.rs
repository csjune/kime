use anyhow::Result;
use futures_util::StreamExt;
use kime_engine_core::{load_raw_config_from_config_dir, IconColor};
use ksni::menu::*;
use ksni::TrayMethods;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use zbus::zvariant::{OwnedValue, Value};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_SETTINGS_IFACE: &str = "org.freedesktop.portal.Settings";
const PORTAL_APPEARANCE_NS: &str = "org.freedesktop.appearance";
const PORTAL_COLOR_SCHEME_KEY: &str = "color-scheme";
const PORTAL_COLOR_SCHEME_DARK: u32 = 1;

const PORTAL_SETUP_TIMEOUT: Duration = Duration::from_secs(2);
const PORTAL_INITIAL_READ_TIMEOUT: Duration = Duration::from_millis(500);
const PORTAL_BACKGROUND_READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputCategory {
    Latin,
    Hangul,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResolvedColor {
    Black,
    White,
}

struct KimeTray {
    category: InputCategory,
    color: ResolvedColor,
}

impl ksni::Tray for KimeTray {
    fn icon_name(&self) -> String {
        self.current_icon_name().into()
    }

    fn id(&self) -> String {
        "kime".into()
    }

    fn title(&self) -> String {
        self.id()
    }

    fn attention_icon_name(&self) -> String {
        self.current_icon_name().into()
    }
    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![StandardItem {
            label: "Exit".into(),
            icon_name: "application-exit".into(),
            activate: Box::new(|_| std::process::exit(0)),
            ..Default::default()
        }
        .into()]
    }
}

const fn icon_name(category: InputCategory, color: ResolvedColor) -> &'static str {
    match (category, color) {
        (InputCategory::Latin, ResolvedColor::Black) => "kime-latin-black",
        (InputCategory::Latin, ResolvedColor::White) => "kime-latin-white",
        (InputCategory::Hangul, ResolvedColor::Black) => "kime-hangul-black",
        (InputCategory::Hangul, ResolvedColor::White) => "kime-hangul-white",
    }
}

const fn color_from_scheme(scheme: u32) -> ResolvedColor {
    if scheme == PORTAL_COLOR_SCHEME_DARK {
        ResolvedColor::White
    } else {
        ResolvedColor::Black
    }
}

fn extract_color_scheme(mut value: &Value<'_>) -> Option<u32> {
    while let Value::Value(inner) = value {
        value = inner;
    }
    match value {
        Value::U32(n) => Some(*n),
        _ => None,
    }
}

fn parse_color_scheme_value(value: &Value<'_>) -> Option<ResolvedColor> {
    match extract_color_scheme(value) {
        Some(scheme) => {
            let color = color_from_scheme(scheme);
            log::debug!("Portal color-scheme={} -> {:?}", scheme, color);
            Some(color)
        }
        None => {
            log::warn!("Unexpected portal color-scheme value: {:?}", value);
            None
        }
    }
}

impl KimeTray {
    pub fn new(color: ResolvedColor) -> Self {
        Self {
            // Set init category Latin
            // TODO: should consider `default_category` config?
            category: InputCategory::Latin,
            color,
        }
    }

    fn current_icon_name(&self) -> &'static str {
        icon_name(self.category, self.color)
    }

    pub fn update_with_bytes(&mut self, bytes: &[u8; 1]) {
        let category = match bytes[0] {
            1 => InputCategory::Hangul,
            _ => InputCategory::Latin,
        };

        self.update(category);
    }

    pub fn update(&mut self, category: InputCategory) {
        log::debug!("Update: {:?}", category);
        self.category = category;
    }

    pub fn set_color(&mut self, color: ResolvedColor) {
        if self.color != color {
            log::debug!("Update icon color: {:?} -> {:?}", self.color, color);
            self.color = color;
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct PortalWatcher {
    proxy: zbus::Proxy<'static>,
    stream: zbus::proxy::SignalStream<'static>,
    owner_stream: zbus::proxy::OwnerChangedStream<'static>,
    retry_initial_read: bool,
}

async fn read_portal_color_scheme(proxy: &zbus::Proxy<'_>) -> Result<OwnedValue, zbus::Error> {
    match proxy
        .call::<_, _, OwnedValue>("ReadOne", &(PORTAL_APPEARANCE_NS, PORTAL_COLOR_SCHEME_KEY))
        .await
    {
        Ok(val) => Ok(val),
        // org.freedesktop.portal.Settings v1 (xdg-desktop-portal < 1.18) only exposes `Read`,
        // which wraps the result in an extra variant unwrapped by `extract_color_scheme`.
        Err(zbus::Error::MethodError(name, _, _))
            if name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod" =>
        {
            proxy
                .call::<_, _, OwnedValue>("Read", &(PORTAL_APPEARANCE_NS, PORTAL_COLOR_SCHEME_KEY))
                .await
        }
        Err(err) => Err(err),
    }
}

enum ReadOutcome {
    Color(ResolvedColor),
    Failed,
    TimedOut,
}

async fn query_portal_color(proxy: &zbus::Proxy<'_>, timeout: Duration) -> ReadOutcome {
    match tokio::time::timeout(timeout, read_portal_color_scheme(proxy)).await {
        Ok(Ok(val)) => match parse_color_scheme_value(&val) {
            Some(color) => ReadOutcome::Color(color),
            None => ReadOutcome::Failed,
        },
        Ok(Err(err)) => {
            log::warn!("Failed to read portal color-scheme: {}", err);
            ReadOutcome::Failed
        }
        Err(_) => {
            log::warn!("Timed out waiting for portal color-scheme ({:?})", timeout);
            ReadOutcome::TimedOut
        }
    }
}

async fn init_portal_color_watcher() -> (ResolvedColor, Option<PortalWatcher>) {
    let subscribe = async {
        let conn = zbus::Connection::session().await?;
        let proxy: zbus::Proxy<'static> = zbus::proxy::Builder::new(&conn)
            .destination(PORTAL_DEST)?
            .path(PORTAL_PATH)?
            .interface(PORTAL_SETTINGS_IFACE)?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        let stream = proxy
            .receive_signal_with_args(
                "SettingChanged",
                &[(0, PORTAL_APPEARANCE_NS), (1, PORTAL_COLOR_SCHEME_KEY)],
            )
            .await?;
        let owner_stream = proxy.receive_owner_changed().await?;
        Ok::<_, zbus::Error>((proxy, stream, owner_stream))
    };

    let (proxy, stream, owner_stream) =
        match tokio::time::timeout(PORTAL_SETUP_TIMEOUT, subscribe).await {
            Ok(Ok(result)) => result,
            Ok(Err(err)) => {
                log::warn!("Portal color-scheme watcher unavailable: {}", err);
                return (ResolvedColor::Black, None);
            }
            Err(_) => {
                log::warn!("Timed out subscribing to portal color-scheme");
                return (ResolvedColor::Black, None);
            }
        };

    // Keep the initial read timeout short so a cold-boot portal activation does
    // not stall socket binding or drop the already-registered signal streams.
    let (initial_color, retry_initial_read) =
        match query_portal_color(&proxy, PORTAL_INITIAL_READ_TIMEOUT).await {
            ReadOutcome::Color(color) => (color, false),
            ReadOutcome::Failed => (ResolvedColor::Black, false),
            ReadOutcome::TimedOut => (ResolvedColor::Black, true),
        };

    (
        initial_color,
        Some(PortalWatcher {
            proxy,
            stream,
            owner_stream,
            retry_initial_read,
        }),
    )
}

async fn apply_color_update(
    handle: &ksni::Handle<KimeTray>,
    current_color: &mut ResolvedColor,
    new_color: ResolvedColor,
) -> bool {
    if new_color == *current_color {
        return true;
    }
    *current_color = new_color;
    handle
        .update(move |tray| {
            tray.set_color(new_color);
        })
        .await
        .is_some()
}

fn spawn_portal_color_watcher(
    handle: ksni::Handle<KimeTray>,
    mut current_color: ResolvedColor,
    mut watcher: PortalWatcher,
) -> AbortOnDrop {
    AbortOnDrop(tokio::spawn(async move {
        if watcher.retry_initial_read {
            if let ReadOutcome::Color(new_color) =
                query_portal_color(&watcher.proxy, PORTAL_BACKGROUND_READ_TIMEOUT).await
            {
                if !apply_color_update(&handle, &mut current_color, new_color).await {
                    log::debug!("Tray service stopped; ending portal color-scheme watcher");
                    return;
                }
            }
        }

        let mut owner_stream_open = true;

        loop {
            tokio::select! {
                msg = watcher.stream.next() => {
                    let Some(msg) = msg else {
                        log::warn!("Portal SettingChanged stream closed");
                        break;
                    };
                    let new_color = {
                        let body = msg.body();
                        match body.deserialize::<(&str, &str, Value<'_>)>() {
                            Ok((ns, key, val))
                                if ns == PORTAL_APPEARANCE_NS && key == PORTAL_COLOR_SCHEME_KEY =>
                            {
                                parse_color_scheme_value(&val)
                            }
                            Ok(_) => None,
                            Err(err) => {
                                log::warn!("Failed to deserialize portal SettingChanged: {}", err);
                                None
                            }
                        }
                    };
                    if let Some(new_color) = new_color {
                        if !apply_color_update(&handle, &mut current_color, new_color).await {
                            log::debug!("Tray service stopped; ending portal color-scheme watcher");
                            break;
                        }
                    }
                }
                owner = watcher.owner_stream.next(), if owner_stream_open => {
                    match owner {
                        Some(Some(_)) => {
                            if let ReadOutcome::Color(new_color) =
                                query_portal_color(&watcher.proxy, PORTAL_BACKGROUND_READ_TIMEOUT)
                                    .await
                            {
                                if !apply_color_update(&handle, &mut current_color, new_color).await
                                {
                                    log::debug!(
                                        "Tray service stopped; ending portal color-scheme watcher"
                                    );
                                    break;
                                }
                            }
                        }
                        Some(None) => {}
                        None => {
                            log::warn!("Portal NameOwnerChanged stream closed");
                            owner_stream_open = false;
                        }
                    }
                }
            }
        }
    }))
}

const EXIT_MESSAGE: &[u8; 1] = b"Z";

async fn try_terminate_previous_server(file_path: &Path) -> Result<()> {
    let mut client = UnixStream::connect(file_path).await?;

    client.write_all(EXIT_MESSAGE).await?;

    Ok(())
}

async fn indicator_server(file_path: &Path, color_cfg: IconColor) -> Result<()> {
    let (initial_color, portal_watcher) = match color_cfg {
        IconColor::Black => (ResolvedColor::Black, None),
        IconColor::White => (ResolvedColor::White, None),
        IconColor::Auto => init_portal_color_watcher().await,
    };

    // Use assume_sni_available to handle the case when desktop environment
    // is not fully initialized yet. This allows the tray to appear later
    // when StatusNotifierWatcher becomes available.
    let handle = KimeTray::new(initial_color)
        .assume_sni_available(true)
        .spawn()
        .await?;

    if file_path.exists() {
        try_terminate_previous_server(file_path).await.ok();
        std::fs::remove_file(file_path).ok();
    }

    let listener = UnixListener::bind(file_path)?;

    let _watcher_task = portal_watcher
        .map(|watcher| spawn_portal_color_watcher(handle.clone(), initial_color, watcher));

    let mut current_bytes = [0; 1];
    let mut read_buf = [0; 1];

    loop {
        let (mut client, _) = listener.accept().await?;

        let timeout = Duration::from_secs(2);

        // Write current state with timeout
        let _ = tokio::time::timeout(timeout, client.write_all(&current_bytes)).await;

        // Shutdown write side
        let _ = client.shutdown().await;

        // Read with timeout
        match tokio::time::timeout(timeout, client.read_exact(&mut read_buf)).await {
            Ok(Ok(_)) => {
                if &read_buf == EXIT_MESSAGE {
                    log::info!("Receive exit message");
                    return Ok(());
                }

                current_bytes = read_buf;

                handle
                    .update(|tray| {
                        tray.update_with_bytes(&current_bytes);
                    })
                    .await;
            }
            _ => {}
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    kime_version::cli_boilerplate!((),);

    let config = load_raw_config_from_config_dir().indicator;
    let run_dir = kime_run_dir::get_run_dir();
    let file_path = run_dir.join("kime-indicator.sock");
    indicator_server(&file_path, config.icon_color)
        .await
        .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_color_scheme_to_icon_color() {
        assert_eq!(color_from_scheme(0), ResolvedColor::Black);
        assert_eq!(color_from_scheme(1), ResolvedColor::White);
        assert_eq!(color_from_scheme(2), ResolvedColor::Black);
        assert_eq!(color_from_scheme(3), ResolvedColor::Black);
        assert_eq!(color_from_scheme(u32::MAX), ResolvedColor::Black);
    }

    #[test]
    fn extracts_plain_and_nested_u32_variants() {
        assert_eq!(extract_color_scheme(&Value::from(1u32)), Some(1));
        assert_eq!(
            extract_color_scheme(&Value::Value(Box::new(Value::from(2u32)))),
            Some(2)
        );
        assert_eq!(extract_color_scheme(&Value::from(1i32)), None);
        assert_eq!(extract_color_scheme(&Value::from("dark")), None);
    }

    #[test]
    fn set_color_preserves_active_category() {
        let mut tray = KimeTray::new(ResolvedColor::Black);
        assert_eq!(tray.current_icon_name(), "kime-latin-black");

        tray.update(InputCategory::Hangul);
        assert_eq!(tray.current_icon_name(), "kime-hangul-black");

        tray.set_color(ResolvedColor::White);
        assert_eq!(tray.current_icon_name(), "kime-hangul-white");

        tray.set_color(ResolvedColor::Black);
        assert_eq!(tray.current_icon_name(), "kime-hangul-black");
    }
}

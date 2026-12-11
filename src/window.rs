use std::process::Command;
use std::sync::mpsc::Sender;

use tao::dpi::LogicalSize;
use tao::error::OsError;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{
    ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget,
};
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS, EventLoopWindowTargetExtMacOS};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::window::{Window, WindowBuilder};
use thiserror::Error;
use tracing::{error, info, warn};
use url::Url;
use wry::http::Request;
use wry::{
    PermissionKind, PermissionResponse, WebView, WebViewBuilder, WebViewBuilderExtDarwin,
    WebViewExtMacOS,
};

use crate::activity::ActivityEvent;
use crate::identity;
use crate::macos::menu;
use crate::macos::page::{self, Ending};
use crate::provider::{self, Claim, Provider, UserAgent};
use crate::tracks::Messages;

const STORE: [u8; 16] = [
    0x7E, 0xB3, 0x40, 0x4B, 0x2F, 0x2D, 0x4D, 0xC8, 0xA2, 0x24, 0x0B, 0xE3, 0x97, 0x1B, 0x67, 0xB0,
];
const DEFAULTS: &str = "/usr/bin/defaults";
const SAFARI: &str = "/Applications/Safari.app/Contents/Info";
const SAFARI_FALLBACK: &str = "27.2";
const WIDTH: f64 = 1280.0;
const HEIGHT: f64 = 800.0;

enum Signal {
    Quit,
}

#[derive(Debug, Error)]
enum WindowError {
    #[error("the window could not be created: {0}")]
    Window(#[from] OsError),
    #[error("the page could not be created: {0}")]
    Page(#[from] wry::Error),
}

/// Remote ends the window's event loop when it is dropped, from whichever thread holds it.
pub struct Remote(EventLoopProxy<Signal>);

impl Drop for Remote {
    fn drop(&mut self) {
        let Self(proxy) = self;
        let _ = proxy.send_event(Signal::Quit);
    }
}

/// Channels is where the window reports: session events to the run loop, page messages to
/// the thread that writes the participant tracks.
pub struct Channels {
    pub events: Sender<ActivityEvent>,
    pub messages: Messages,
}

/// Shell is the event loop the meeting window lives in.
pub struct Shell(EventLoop<Signal>);

struct Meeting {
    webview: WebView,
    window: Window,
    url: Url,
}

impl Drop for Meeting {
    fn drop(&mut self) {
        let Self {
            webview,
            window: _,
            url: _,
        } = self;
        match page::end(&webview.webview()) {
            Ending::Ended => {}
            Ending::Unsupported => {
                warn!("this WebKit cannot end a page, so the meeting page can outlive its window");
            }
        }
    }
}

/// shell prepares the event loop on the calling thread, which has to be the main one.
pub fn shell() -> (Shell, Remote) {
    let mut event_loop = EventLoopBuilder::<Signal>::with_user_event().build();
    event_loop.set_activation_policy(ActivationPolicy::Accessory);
    let remote = Remote(event_loop.create_proxy());
    (Shell(event_loop), remote)
}

impl Shell {
    /// run opens a window for every meeting link macOS hands over, until the Remote is dropped.
    pub fn run(self, channels: Channels) {
        let Self(mut event_loop) = self;
        menu::install(identity::NAME);
        let safari = safari_version();
        let mut meeting = None;
        event_loop.run_return(move |event, target, control_flow| {
            *control_flow = ControlFlow::Wait;
            match event {
                Event::Opened { urls } => {
                    for url in urls {
                        open(target, &mut meeting, &url, &safari, &channels);
                    }
                }
                Event::WindowEvent {
                    window_id: _,
                    event: WindowEvent::CloseRequested,
                    ..
                } => close(target, &mut meeting, &channels),
                Event::WindowEvent { .. } => {}
                Event::UserEvent(Signal::Quit) => *control_flow = ControlFlow::Exit,
                Event::NewEvents(_)
                | Event::DeviceEvent { .. }
                | Event::MainEventsCleared
                | Event::RedrawRequested(_)
                | Event::RedrawEventsCleared
                | Event::LoopDestroyed
                | Event::Reopen { .. } => {}
                _ => {}
            }
        });
    }
}

fn open(
    target: &EventLoopWindowTarget<Signal>,
    meeting: &mut Option<Meeting>,
    url: &Url,
    safari: &str,
    channels: &Channels,
) {
    let Some(Claim { provider, url }) = provider::claim(url) else {
        warn!(
            "no provider opens links on {}",
            url.host_str().unwrap_or("an address with no host")
        );
        return;
    };
    if let Some(Meeting {
        webview: _,
        window,
        url: current,
    }) = meeting
        && *current == url
    {
        window.set_focus();
        return;
    }
    let Channels { events, messages } = channels;
    let (window, webview) = match build(target, provider, &url, safari, messages.clone()) {
        Ok(built) => built,
        Err(failure) => {
            error!("the {} window did not open: {failure}", provider.name());
            return;
        }
    };
    target.set_activation_policy_at_runtime(ActivationPolicy::Regular);
    window.set_focus();
    *meeting = Some(Meeting {
        webview,
        window,
        url,
    });
    info!("the {} window opened", provider.name());
    let _ = events.send(ActivityEvent::WindowOpened {
        provider: provider.name(),
    });
}

fn close(
    target: &EventLoopWindowTarget<Signal>,
    meeting: &mut Option<Meeting>,
    channels: &Channels,
) {
    let Some(_closed) = meeting.take() else {
        return;
    };
    target.set_activation_policy_at_runtime(ActivationPolicy::Accessory);
    info!("the meeting window closed");
    let Channels {
        events,
        messages: _,
    } = channels;
    let _ = events.send(ActivityEvent::WindowClosed);
}

fn build(
    target: &EventLoopWindowTarget<Signal>,
    provider: &'static dyn Provider,
    url: &Url,
    safari: &str,
    messages: Messages,
) -> Result<(Window, WebView), WindowError> {
    let window = WindowBuilder::new()
        .with_title(identity::NAME)
        .with_inner_size(LogicalSize::new(WIDTH, HEIGHT))
        .build(target)?;
    let webview = WebViewBuilder::new()
        .with_url(url.as_str())
        .with_user_agent(user_agent(provider.user_agent(), safari))
        .with_initialization_script_for_main_only(provider.script(), false)
        .with_autoplay(true)
        .with_data_store_identifier(STORE)
        .with_permission_handler(permit)
        .with_ipc_handler(move |request: Request<String>| {
            if !from_provider(provider, &request) {
                return;
            }
            messages.post(request.into_body());
        })
        .build(&window)?;
    Ok((window, webview))
}

fn from_provider(provider: &dyn Provider, request: &Request<String>) -> bool {
    let Ok(frame) = Url::parse(&request.uri().to_string()) else {
        return false;
    };
    provider.claims(&frame).is_some()
}

fn permit(kind: PermissionKind) -> PermissionResponse {
    match kind {
        PermissionKind::Microphone | PermissionKind::Camera => PermissionResponse::Allow,
        PermissionKind::Geolocation
        | PermissionKind::Notifications
        | PermissionKind::ClipboardRead
        | PermissionKind::DisplayCapture
        | PermissionKind::Midi
        | PermissionKind::Sensors
        | PermissionKind::MediaKeySystemAccess
        | PermissionKind::LocalFonts
        | PermissionKind::WindowManagement
        | PermissionKind::PointerLock
        | PermissionKind::AutomaticDownloads
        | PermissionKind::FileSystemAccess
        | PermissionKind::Autoplay
        | PermissionKind::Other => PermissionResponse::Default,
        _ => PermissionResponse::Default,
    }
}

fn user_agent(agent: UserAgent, safari: &str) -> String {
    match agent {
        UserAgent::Safari => format!(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{safari} Safari/605.1.15"
        ),
    }
}

fn safari_version() -> String {
    let read = Command::new(DEFAULTS)
        .args(["read", SAFARI, "CFBundleShortVersionString"])
        .output();
    let Ok(output) = read else {
        return SAFARI_FALLBACK.to_owned();
    };
    let version = String::from_utf8_lossy(&output.stdout);
    let version = version.trim();
    if !output.status.success() || version.is_empty() {
        return SAFARI_FALLBACK.to_owned();
    }
    version.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_safari_user_agent_carries_the_installed_safari_version() {
        assert_eq!(
            user_agent(UserAgent::Safari, "27.2"),
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/27.2 Safari/605.1.15"
        );
    }

    #[test]
    fn the_installed_safari_reports_a_version() {
        let version = safari_version();
        assert!(version.contains('.'), "{version}");
    }

    #[test]
    fn a_message_counts_only_from_a_page_its_provider_claims() {
        let Some(Claim { provider, url: _ }) =
            provider::claim(&Url::parse("https://meet.google.com/abc-defg-hij").expect("a url"))
        else {
            panic!("the link was not claimed");
        };
        let own = Request::builder()
            .uri("https://meet.google.com/abc-defg-hij")
            .body(String::new())
            .expect("a request");
        let foreign = Request::builder()
            .uri("https://ads.example.com/frame")
            .body(String::new())
            .expect("a request");
        assert!(from_provider(provider, &own));
        assert!(!from_provider(provider, &foreign));
    }
}

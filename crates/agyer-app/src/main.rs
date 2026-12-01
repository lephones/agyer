mod app_types;
mod code_viewer;
mod image_viewer;
mod markdown_viewer;
mod sidebar_files;
mod sidebar_sessions;
mod tab_container;
mod terminal_view;
mod theme;
mod workspace;

use std::sync::Arc;

use agyer_core::backend::{HostId, LocalBackend};
use agyer_core::config::AppConfig;
use agyer_core::state::AppState;
use gpui::{
    px, size, App, AppContext, Application, Bounds, Focusable, KeyBinding, Menu, MenuItem,
    SystemMenuType, TitlebarOptions, WindowBounds, WindowOptions,
};
use gpui_component::Root;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::app_types::{
    format_window_title, AppGlobals, ClearTerminal, ClipboardSingleLineJoin,
    ClipboardSingleLineSpace, CloseActiveTab, FindInActiveView, FocusSessionSearch, FocusTab1,
    FocusTab2, FocusTab3, FocusTab4, FocusTab5, FocusTab6, FocusTab7, FocusTab8, FocusTab9,
    NewManualTerminal, NewWindow, OpenPreferences, OpenScriptsDir, QuitApp, SaveActiveFile,
    TerminalTab, TerminalTabPrev, ToggleFilesSidebar, ToggleSessionsSidebar, TokioRuntimeGlobal,
};
use crate::workspace::{WindowLauncherGlobal, WorkspaceView};

fn open_workspace_window(host_id: HostId, initial_session_id: Option<String>, cx: &mut App) {
    let globals = cx.global::<AppGlobals>().clone();
    let win_w = globals.state.window.width.max(960.0);
    let win_h = globals.state.window.height.max(640.0);
    let bounds = Bounds::centered(None, size(px(win_w), px(win_h)), cx);
    let initial_title = format_window_title(&host_id, None);

    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(initial_title.into()),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        focus: true,
        show: true,
        is_movable: true,
        is_resizable: true,
        is_minimizable: true,
        ..Default::default()
    };

    if let Err(err) = cx.open_window(options, |window, cx| {
        let workspace = cx.new(|cx| {
            WorkspaceView::new_with_initial_session(
                host_id,
                initial_session_id,
                globals.config.clone(),
                globals.state.clone(),
                globals.inherited_path.clone(),
                window,
                cx,
            )
        });
        let focus = workspace.read(cx).focus_handle(cx);
        window.focus(&focus);
        cx.new(|cx| Root::new(workspace, window, cx))
    }) {
        warn!("failed to open workspace window: {err:#}");
    }
}

fn bind_global_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-b", ToggleSessionsSidebar, None),
        KeyBinding::new("cmd-shift-e", ToggleFilesSidebar, None),
        KeyBinding::new("cmd-1", FocusTab1, None),
        KeyBinding::new("cmd-2", FocusTab2, None),
        KeyBinding::new("cmd-3", FocusTab3, None),
        KeyBinding::new("cmd-4", FocusTab4, None),
        KeyBinding::new("cmd-5", FocusTab5, None),
        KeyBinding::new("cmd-6", FocusTab6, None),
        KeyBinding::new("cmd-7", FocusTab7, None),
        KeyBinding::new("cmd-8", FocusTab8, None),
        KeyBinding::new("cmd-9", FocusTab9, None),
        KeyBinding::new("cmd-t", NewManualTerminal, None),
        KeyBinding::new("cmd-w", CloseActiveTab, None),
        KeyBinding::new("cmd-n", NewWindow, None),
        KeyBinding::new("cmd-shift-f", FocusSessionSearch, None),
        KeyBinding::new("cmd-f", FindInActiveView, None),
        KeyBinding::new("cmd-s", SaveActiveFile, None),
        KeyBinding::new("cmd-k", ClearTerminal, None),
        KeyBinding::new("cmd-,", OpenPreferences, None),
        KeyBinding::new("cmd-q", QuitApp, None),
        KeyBinding::new("cmd-shift-j", ClipboardSingleLineJoin, None),
        KeyBinding::new("cmd-alt-j", ClipboardSingleLineSpace, None),
        KeyBinding::new("tab", TerminalTab, Some("Terminal")),
        KeyBinding::new("shift-tab", TerminalTabPrev, Some("Terminal")),
    ]);
}

fn set_app_menus(cx: &mut App) {
    cx.set_menus(vec![
        Menu {
            name: "agyer".into(),
            items: vec![
                MenuItem::action("首选项...", OpenPreferences),
                MenuItem::separator(),
                MenuItem::os_submenu("服务", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("退出 agyer", QuitApp),
            ],
        },
        Menu {
            name: "文件".into(),
            items: vec![
                MenuItem::action("新建窗口", NewWindow),
                MenuItem::action("新建终端标签页", NewManualTerminal),
                MenuItem::action("关闭标签页", CloseActiveTab),
            ],
        },
        Menu {
            name: "视图".into(),
            items: vec![
                MenuItem::action("切换会话侧边栏", ToggleSessionsSidebar),
                MenuItem::action("切换文件侧边栏", ToggleFilesSidebar),
            ],
        },
        Menu {
            name: "工具".into(),
            items: vec![
                MenuItem::action("剪贴板转单行（直连）", ClipboardSingleLineJoin),
                MenuItem::action("剪贴板转单行（空格合并）", ClipboardSingleLineSpace),
                MenuItem::separator(),
                MenuItem::action("打开脚本目录...", OpenScriptsDir),
            ],
        },
    ]);
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("agyer-tokio")
        .build()
        .expect("failed to initialize Tokio runtime");
    let tokio_handle = tokio_rt.handle().clone();

    let config = match AppConfig::load_or_create() {
        Ok(cfg) => cfg,
        Err(err) => {
            warn!("failed to load config.toml, using defaults: {err}");
            AppConfig::default()
        }
    };
    let state = match AppState::load() {
        Ok(st) => st,
        Err(err) => {
            warn!("failed to load state.json, using defaults: {err}");
            AppState::default()
        }
    };
    let inherited_path = LocalBackend::detect_login_shell_path();
    let initial_host = HostId::from_storage_key(&state.last_host);

    info!(host = %initial_host, "starting agyer");

    let app = Application::new();
    app.run(move |cx: &mut App| {
        gpui_component::init(cx);
        cx.set_global(TokioRuntimeGlobal {
            handle: tokio_handle.clone(),
        });
        cx.set_global(AppGlobals {
            config: config.clone(),
            state: state.clone(),
            inherited_path: inherited_path.clone(),
        });
        cx.set_global(WindowLauncherGlobal {
            open_window: Arc::new(|host, session_id, cx| {
                open_workspace_window(host, session_id, cx);
            }),
        });

        bind_global_keys(cx);
        set_app_menus(cx);
        cx.on_action(|_: &QuitApp, cx: &mut App| cx.quit());
        cx.on_action(|_: &NewWindow, cx: &mut App| {
            open_workspace_window(HostId::Local, None, cx);
        });

        open_workspace_window(initial_host.clone(), None, cx);
        cx.activate(true);
    });

    drop(tokio_rt);
}

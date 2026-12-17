pub mod bench;
mod commands;
mod services;
pub mod tools;

use std::sync::Arc;

use commands::{
    clear_history, execute_automation, get_bridge_pairing_code, get_status,
    reset_bridge_pairing_code, send_message, stop_generation, AgentState, CancelState,
};
use services::agent::build_agent;
use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Manager,
};
use tokio::sync::Mutex;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            // ── Approval gate (native dialogs for risky actions) ───
            tools::gate::install(app.handle().clone());

            // ── Build ZeptoAgent (persists across all commands) ────
            match build_agent() {
                Ok(agent) => {
                    app.manage(AgentState(Some(agent)));
                }
                Err(e) => {
                    eprintln!("Warning: Agent not available: {e}");
                    app.manage(AgentState(None));
                }
            }

            // ── Cancellation state ─────────────────────────────────
            let cancel = Arc::new(Mutex::new(None));
            services::kill_switch::install(cancel.clone());
            app.manage(CancelState(cancel));

            // ── System tray ──────────────────────────────────────
            let show_item = MenuItem::with_id(app, "show", "Show Window", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &quit_item])?;

            TrayIconBuilder::new()
                .icon(app.default_window_icon().cloned().unwrap())
                .menu(&menu)
                .tooltip("ZeptoBot")
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app)?;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            send_message,
            clear_history,
            get_status,
            execute_automation,
            stop_generation,
            get_bridge_pairing_code,
            reset_bridge_pairing_code,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

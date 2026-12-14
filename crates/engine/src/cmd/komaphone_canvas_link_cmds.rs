//! Explicit native profile binding commands; no supplied identity is trusted.
use crate::cmd::komaphone_params::empty;
use crate::{
    EngineError,
    commands::{CommandSpec, always},
};
use serde_json::json;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            id: "komaphone.canvas.link.status",
            label: "Local canvas account binding",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: always,
            journal: false,
            run: |session, params| {
                empty(params, "canvas link")?;
                session.poll_canvases();
                serde_json::to_value(&session.canvases.link).map_err(|e| EngineError::Other(e.to_string()))
            },
        },
        CommandSpec {
            id: "komaphone.canvas.link",
            label: "Link local canvases to current profile",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: always,
            journal: false,
            run: |session, params| {
                empty(params, "canvas link")?;
                session.canvas_link_identity(false)?;
                Ok(json!({"pending":true,"linked":false}))
            },
        },
        CommandSpec {
            id: "komaphone.canvas.link.rollback",
            label: "Roll back local profile binding",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: always,
            journal: false,
            run: |session, params| {
                empty(params, "canvas link")?;
                session.canvas_link_identity(true)?;
                Ok(json!({"pending":true}))
            },
        },
    ]
}

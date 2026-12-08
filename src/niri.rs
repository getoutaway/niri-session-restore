//! Thin typed wrapper around the niri IPC socket.

use std::collections::HashMap;

use anyhow::{anyhow, Context, Result};
use niri_ipc::{Action, Output, Reply, Request, Response, Window, Workspace};

pub struct Niri {
    socket: niri_ipc::socket::Socket,
    action_errors: Vec<String>,
}

impl Niri {
    pub fn connect() -> Result<Self> {
        let socket = niri_ipc::socket::Socket::connect()
            .context("cannot connect to niri IPC (is NIRI_SOCKET set?)")?;
        Ok(Self {
            socket,
            action_errors: Vec::new(),
        })
    }

    fn send(&mut self, request: Request) -> Result<Response> {
        let reply: Reply = self
            .socket
            .send(request)
            .context("failed to talk to niri IPC socket")?;
        reply.map_err(|e| anyhow!("niri rejected the request: {e}"))
    }

    pub fn action(&mut self, action: Action) -> Result<()> {
        let label = match &action {
            // The command line may contain secrets; never keep it for diagnostics.
            Action::SpawnSh { .. } => "SpawnSh".to_string(),
            _ => format!("{action:?}"),
        };
        let result = self
            .send(Request::Action(action))
            .and_then(|response| match response {
                Response::Handled => Ok(()),
                other => Err(anyhow!("unexpected response to action: {other:?}")),
            });
        if let Err(err) = &result {
            self.action_errors.push(format!("{label}: {err:#}"));
        }
        result
    }

    /// Action failures seen since the last call; cleared on return.
    pub fn take_action_errors(&mut self) -> Vec<String> {
        std::mem::take(&mut self.action_errors)
    }

    pub fn windows(&mut self) -> Result<Vec<Window>> {
        match self.send(Request::Windows)? {
            Response::Windows(w) => Ok(w),
            other => Err(anyhow!("unexpected response to Windows: {other:?}")),
        }
    }

    pub fn workspaces(&mut self) -> Result<Vec<Workspace>> {
        match self.send(Request::Workspaces)? {
            Response::Workspaces(w) => Ok(w),
            other => Err(anyhow!("unexpected response to Workspaces: {other:?}")),
        }
    }

    pub fn outputs(&mut self) -> Result<HashMap<String, Output>> {
        match self.send(Request::Outputs)? {
            Response::Outputs(o) => Ok(o),
            other => Err(anyhow!("unexpected response to Outputs: {other:?}")),
        }
    }

    pub fn version(&mut self) -> Result<String> {
        match self.send(Request::Version)? {
            Response::Version(v) => Ok(v),
            other => Err(anyhow!("unexpected response to Version: {other:?}")),
        }
    }
}

/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::{env, io, process};

use serde::{Deserialize, Serialize};
use servo_config::opts::Opts;
use servo_config::prefs::Preferences;

use crate::dedicatedworker::DedicatedWorkerUnprivilegedContent;
use crate::event_loop::NewScriptEventLoopProcessInfo;
use crate::serviceworker::ServiceWorkerUnprivilegedContent;
use crate::sharedworker::SharedWorkerUnprivilegedContent;

#[derive(Deserialize, Serialize)]
#[expect(clippy::large_enum_variant)]
pub enum UnprivilegedContent {
    ScriptEventLoop(NewScriptEventLoopProcessInfo),
    ServiceWorker(ServiceWorkerUnprivilegedContent),
    SharedWorker(SharedWorkerUnprivilegedContent),
    DedicatedWorker(DedicatedWorkerUnprivilegedContent),
}

impl UnprivilegedContent {
    pub fn opts(&self) -> Opts {
        match self {
            UnprivilegedContent::ScriptEventLoop(content) => content.opts.clone(),
            UnprivilegedContent::ServiceWorker(content) => content.opts.clone(),
            UnprivilegedContent::SharedWorker(content) => content.opts.clone(),
            UnprivilegedContent::DedicatedWorker(content) => content.opts.clone(),
        }
    }

    pub fn sandbox_requested(&self) -> bool {
        match self {
            UnprivilegedContent::ScriptEventLoop(content) => content.opts.sandbox,
            UnprivilegedContent::ServiceWorker(content) => content.opts.sandbox,
            UnprivilegedContent::SharedWorker(content) => content.opts.sandbox,
            UnprivilegedContent::DedicatedWorker(content) => content.opts.sandbox,
        }
    }

    pub fn prefs(&self) -> &Preferences {
        match self {
            UnprivilegedContent::ScriptEventLoop(content) => &content.prefs,
            UnprivilegedContent::ServiceWorker(content) => &content.prefs,
            UnprivilegedContent::SharedWorker(content) => &content.prefs,
            UnprivilegedContent::DedicatedWorker(content) => &content.prefs,
        }
    }
}

/// The sandbox policy applied to every content process before the script
/// engine starts.
///
/// Platform backends already allow the system files needed by the runtime
/// (fonts, shared libraries, random device); this adds the read-only files and
/// directories supplied by the embedder's resource reader.
pub fn content_process_sandbox_profile() -> servo_sandbox::SandboxProfile {
    let mut profile = servo_sandbox::SandboxProfile::new();
    for path in embedder_traits::resources::sandbox_access_files() {
        profile.add_read_only_file(path);
    }
    for path in embedder_traits::resources::sandbox_access_files_dirs() {
        profile.add_read_only_dir(path);
    }
    profile
}

#[cfg(target_os = "ios")]
pub fn spawn_multiprocess(
    _content: UnprivilegedContent,
) -> Result<crate::process_manager::Process, ipc_channel::IpcError> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "multiprocess is unavailable on iOS",
    )
    .into())
}

#[cfg(not(target_os = "ios"))]
pub fn spawn_multiprocess(
    content: UnprivilegedContent,
) -> Result<crate::process_manager::Process, ipc_channel::IpcError> {
    use ipc_channel::ipc::{IpcOneShotServer, IpcSender};

    let sandbox_requested = content.sandbox_requested();
    if sandbox_requested && !servo_sandbox::is_supported() {
        let reason = servo_sandbox::unsupported_reason()
            .unwrap_or("content process sandbox is unavailable on this platform");
        return Err(io::Error::new(io::ErrorKind::Unsupported, reason).into());
    }

    let (server, token) = IpcOneShotServer::<IpcSender<UnprivilegedContent>>::new()?;

    let path_to_self = env::current_exe()?;
    let mut child_process = process::Command::new(path_to_self);
    if sandbox_requested {
        // Never leak the host environment into a sandboxed content process.
        // `setup_common` re-adds only the explicitly allowed variables.
        child_process.env_clear();
        // The bootstrap token is passed through argv and IPC sockets are
        // created after exec, so no inherited descriptor is required. Close
        // every inherited fd above stdio before exec to prevent accidental
        // writable-file or pre-opened AF_UNIX datagram leaks into the sandbox.
        #[cfg(unix)]
        servo_sandbox::close_inherited_fds_on_spawn(&mut child_process);
    }
    setup_common(&mut child_process, token);

    let child = crate::process_manager::Process::spawn(&mut child_process)?;
    let (_receiver, sender) = server.accept()?;
    sender.send(content)?;

    Ok(child)
}

fn setup_common(command: &mut process::Command, token: String) {
    command.arg("--content-process");
    command.arg(token);

    if let Ok(value) = env::var("RUST_BACKTRACE") {
        command.env("RUST_BACKTRACE", value);
    }

    if let Ok(value) = env::var("RUST_LOG") {
        command.env("RUST_LOG", value);
    }
}

/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! An actor-based remote devtools server implementation. Only tested with
//! nightly Firefox versions at time of writing. Largely based on
//! reverse-engineering of Firefox chrome devtool logs and reading of
//! [code](https://searchfox.org/mozilla-central/source/devtools/server).

#![crate_name = "devtools"]
#![crate_type = "rlib"]
#![deny(unsafe_code)]

use std::borrow::ToOwned;
use std::collections::HashMap;
use std::io::Read;
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use devtools_traits::{
    ChromeToDevtoolsControlMsg, ConsoleLogLevel, ConsoleMessage, ConsoleMessageFields,
    DebuggerValue, DevtoolScriptControlMsg, DevtoolsControlMsg, DevtoolsPageInfo, DomMutation,
    EnvironmentInfo, FrameInfo, FrameOffset, NavigationState, NetworkEvent, PauseReason,
    ScriptToDevtoolsControlMsg, SourceInfo, WorkerId, get_time_stamp,
};
use embedder_traits::{AllowOrDeny, DevtoolsConnectionId, EmbedderMsg, EmbedderProxy};
use log::warn;
use malloc_size_of::MallocSizeOf;
use malloc_size_of_derive::MallocSizeOf;
use profile_traits::path;
use rand::{Rng, rng};
use resource::{ResourceArrayType, ResourceAvailable};
use rustc_hash::FxHashMap;
use serde::Serialize;
use serde_json::{Map, Number, Value};
use servo_base::generic_channel::{self, GenericSender};
use servo_base::id::{BrowsingContextId, PipelineId, WebViewId};
use servo_config::pref;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::actor::{Actor, ActorEncode, ActorRegistry, new_actor_name};
use crate::actors::browsing_context::BrowsingContextActor;
use crate::actors::console::{ConsoleActor, ConsoleResource, DevtoolsConsoleMessage, Root};
use crate::actors::environment::EnvironmentActor;
use crate::actors::frame::FrameActor;
use crate::actors::framerate::FramerateActor;
use crate::actors::inspector::InspectorActor;
use crate::actors::inspector::walker::WalkerActor;
use crate::actors::network_event::NetworkEventActor;
use crate::actors::object::{ObjectActor, ObjectPropertyDescriptor};
use crate::actors::pause::PauseActor;
use crate::actors::root::RootActor;
use crate::actors::source::SourceActor;
use crate::actors::thread::{ThreadActor, ThreadInterruptedReply};
use crate::actors::watcher::WatcherActor;
use crate::actors::worker::{WorkerTargetActor, WorkerType};
use crate::id::IdMap;
use crate::network_handler::handle_network_event;
use crate::protocol::{DevtoolsConnection, JsonPacketStream};

mod actor;
/// <https://searchfox.org/mozilla-central/source/devtools/server/actors>
mod actors {
    pub mod blackboxing;
    pub mod breakpoint;
    pub mod browsing_context;
    pub mod console;
    pub mod device;
    pub mod environment;
    pub mod frame;
    pub mod framerate;
    pub mod inspector;
    pub mod long_string;
    pub mod memory;
    pub mod network_event;
    pub mod object;
    pub mod pause;
    pub mod performance;
    pub mod preference;
    pub mod process;
    pub mod property_iterator;
    pub mod reflow;
    pub mod root;
    pub mod source;
    pub mod stylesheets;
    pub mod symbol_iterator;
    pub mod tab;
    pub mod thread;
    pub mod timeline;
    pub mod watcher;
    pub mod worker;
}
mod id;
mod listener;
mod network_handler;
mod protocol;
use listener::DevtoolsListener;
mod resource;
use profile_traits::mem::{
    ProcessReports, ProfilerChan, Report, ReportKind, perform_memory_report,
};

#[derive(Clone, Debug, Eq, Hash, PartialEq, MallocSizeOf)]
enum UniqueId {
    Pipeline(PipelineId),
    Worker(WorkerId),
}

#[derive(Serialize)]
pub(crate) struct EmptyReplyMsg {
    pub from: String,
}

#[derive(Serialize)]
pub(crate) struct ActorMsg {
    pub actor: String,
}

/// Spin up a devtools server that listens for connections on the specified port.
pub fn start_server(
    embedder: EmbedderProxy,
    mem_profiler_chan: ProfilerChan,
) -> Sender<DevtoolsControlMsg> {
    let (sender, receiver) = unbounded();
    {
        let sender = sender.clone();
        let sender2 = sender.clone();
        thread::Builder::new()
            .name("Devtools".to_owned())
            .spawn(move || {
                mem_profiler_chan.run_with_memory_reporting(
                    || {
                        if let Some(instance) = DevtoolsInstance::create(sender, receiver, embedder)
                        {
                            instance.run()
                        }
                    },
                    String::from("devtools-reporter"),
                    sender2,
                    |chan| {
                        DevtoolsControlMsg::FromChrome(
                            ChromeToDevtoolsControlMsg::CollectMemoryReport(chan),
                        )
                    },
                )
            })
            .expect("Thread spawning failed");
    }
    sender
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, MallocSizeOf)]
pub(crate) struct StreamId(u32);

#[derive(MallocSizeOf)]
struct DevtoolsInstance {
    #[conditional_malloc_size_of]
    registry: Arc<ActorRegistry>,
    #[conditional_malloc_size_of]
    id_map: Arc<Mutex<IdMap>>,
    browsing_contexts: FxHashMap<BrowsingContextId, String>,
    /// This is handed to clients so they can notify the devtools instance when
    /// their connection closes.
    sender: Sender<DevtoolsControlMsg>,
    receiver: Receiver<DevtoolsControlMsg>,
    pipelines: FxHashMap<PipelineId, BrowsingContextId>,
    actor_workers: FxHashMap<WorkerId, String>,
    actor_requests: HashMap<Uuid, String>,
    /// A map of active TCP connections to devtools clients.
    ///
    /// Client threads remove their connection from here once they exit.
    #[conditional_malloc_size_of]
    connections: Arc<Mutex<FxHashMap<StreamId, DevtoolsConnection>>>,
    next_resource_id: u64,
    #[ignore_malloc_size_of = "OS event waker and listener thread"]
    listener: DevtoolsListener,
}

impl DevtoolsInstance {
    fn create(
        sender: Sender<DevtoolsControlMsg>,
        receiver: Receiver<DevtoolsControlMsg>,
        embedder: EmbedderProxy,
    ) -> Option<Self> {
        let address = if pref!(devtools_server_listen_address).is_empty() {
            SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), 7000)
        } else if let Ok(addr) = SocketAddr::from_str(&pref!(devtools_server_listen_address)) {
            addr
        } else if let Ok(port) = pref!(devtools_server_listen_address).parse() {
            SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), port)
        } else {
            SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), 7000)
        };
        Self::listen_at(address, sender, receiver, embedder)
    }

    fn listen_at(
        address: SocketAddr,
        sender: Sender<DevtoolsControlMsg>,
        receiver: Receiver<DevtoolsControlMsg>,
        embedder: EmbedderProxy,
    ) -> Option<Self> {
        println!("Binding devtools to {address}");

        let mut random = rng();
        let token = format!("{:016x}{:016x}", random.next_u64(), random.next_u64());
        let listener = TcpListener::bind(address).and_then(|socket| {
            let port = socket.local_addr()?.port();
            let stopping = Arc::new(AtomicBool::new(false));
            let clients = start_devtools_authorization(
                embedder.clone(),
                token.clone(),
                sender.clone(),
                stopping.clone(),
            );
            DevtoolsListener::start(socket, clients, stopping).map(|listener| (listener, port))
        });
        embedder.send(EmbedderMsg::OnDevtoolsStarted(
            listener.as_ref().map(|(_, port)| *port).map_err(|_| ()),
            token,
        ));
        let (listener, _) = listener.ok()?;

        // Create basic actors
        let mut registry = ActorRegistry::default();
        RootActor::register(&mut registry);

        Some(Self {
            registry: Arc::new(registry),
            id_map: Arc::new(Mutex::new(IdMap::default())),
            browsing_contexts: FxHashMap::default(),
            pipelines: FxHashMap::default(),
            sender: sender.clone(),
            receiver,
            actor_requests: HashMap::new(),
            actor_workers: FxHashMap::default(),
            connections: Default::default(),
            next_resource_id: 1,
            listener,
        })
    }

    fn add_client(&self, stream: TcpStream, id: StreamId) {
        if self.connections.lock().unwrap().len() >= DEVTOOLS_MAX_CLIENTS {
            return;
        }
        if stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .is_err()
        {
            return;
        }
        let mut connection: DevtoolsConnection = stream.into();
        let greeting = self.registry.encode::<RootActor, _>("root");
        if connection.write_json_packet(&greeting).is_err() {
            return;
        }

        // Send the greeting before making the connection visible to broadcasters.
        let first = {
            let mut connections = self.connections.lock().unwrap();
            let first = connections.is_empty();
            connections.insert(id, connection.clone());
            first
        };
        let registry = self.registry.clone();
        let connections = self.connections.clone();
        let sender = self.sender.clone();
        if let Err(error) = thread::Builder::new()
            .name("DevtoolsClientHandler".to_owned())
            .spawn(move || handle_client(registry, connection, id, connections, sender))
        {
            if let Some(connection) = self.connections.lock().unwrap().remove(&id) {
                let _ = connection.shutdown(Shutdown::Both);
            }
            warn!("Could not start DevTools client handler: {error}");
            return;
        }
        if first {
            for name in self.browsing_contexts.values() {
                self.registry
                    .find::<BrowsingContextActor>(name)
                    .instruct_script_to_send_live_updates(true);
            }
        }
    }

    fn run(mut self) {
        let mut next_id = StreamId(0);
        while let Ok(msg) = self.receiver.recv() {
            match msg {
                DevtoolsControlMsg::FromChrome(ChromeToDevtoolsControlMsg::AddClient(stream)) => {
                    let id = next_id;
                    next_id = StreamId(id.0 + 1);

                    self.add_client(stream, id);
                },
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::FramerateTick(
                    actor_name,
                    tick,
                )) => self.handle_framerate_tick(actor_name, tick),
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::TitleChanged(
                    pipeline,
                    title,
                )) => self.handle_title_changed(pipeline, title),
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::NewGlobal(
                    ids,
                    script_sender,
                    pageinfo,
                )) => self.handle_new_global(ids, script_sender, pageinfo),
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::Navigate(
                    browsing_context,
                    state,
                )) => self.handle_navigate(browsing_context, state),
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::ConsoleAPI(
                    pipeline_id,
                    console_message,
                    worker_id,
                )) => {
                    let console_message =
                        DevtoolsConsoleMessage::new(console_message, &self.registry);
                    self.handle_console_resource(
                        pipeline_id,
                        worker_id,
                        ConsoleResource::ConsoleMessage(console_message),
                    );
                },
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::ClearConsole(
                    pipeline_id,
                    worker_id,
                )) => self.handle_clear_console(pipeline_id, worker_id),
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::CreateSourceActor(
                    script_sender,
                    pipeline_id,
                    source_info,
                )) => self.handle_create_source_actor(script_sender, pipeline_id, source_info),
                DevtoolsControlMsg::FromScript(
                    ScriptToDevtoolsControlMsg::UpdateSourceContent(pipeline_id, source_content),
                ) => self.handle_update_source_content(pipeline_id, source_content),
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::ReportPageError(
                    pipeline_id,
                    page_error,
                )) => self.handle_console_resource(
                    pipeline_id,
                    None,
                    ConsoleResource::PageError(page_error.into()),
                ),
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::ReportCSSError(
                    pipeline_id,
                    css_error,
                )) => {
                    let console_message = ConsoleMessage {
                        fields: ConsoleMessageFields {
                            level: ConsoleLogLevel::Warn,
                            filename: css_error.filename,
                            line_number: css_error.line,
                            column_number: css_error.column,
                            time_stamp: get_time_stamp(),
                        },
                        arguments: vec![DebuggerValue::StringValue(css_error.msg)],
                        stacktrace: None,
                    };
                    let console_message =
                        DevtoolsConsoleMessage::new(console_message, &self.registry);

                    self.handle_console_resource(
                        pipeline_id,
                        None,
                        ConsoleResource::ConsoleMessage(console_message),
                    )
                },
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::DomMutation(
                    pipeline_id,
                    dom_mutation,
                )) => {
                    self.handle_dom_mutation(pipeline_id, dom_mutation);
                },
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::DebuggerPause(
                    pipeline_id,
                    frame_offset,
                    pause_reason,
                )) => self.handle_debugger_pause(pipeline_id, frame_offset, pause_reason),
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::CreateFrameActor(
                    result_sender,
                    pipeline_id,
                    frame_info,
                )) => self.handle_create_frame_actor(result_sender, pipeline_id, frame_info),
                DevtoolsControlMsg::FromScript(ScriptToDevtoolsControlMsg::CreateObjectActor(
                    result_sender,
                    value,
                )) => self.handle_create_object_actor(result_sender, value),
                DevtoolsControlMsg::FromScript(
                    ScriptToDevtoolsControlMsg::CreateEnvironmentActor(
                        result_sender,
                        environment,
                        parent,
                        actor,
                    ),
                ) => {
                    self.handle_create_environment_actor(result_sender, environment, parent, actor)
                },
                DevtoolsControlMsg::FromChrome(ChromeToDevtoolsControlMsg::NetworkEvent(
                    request_id,
                    network_event,
                )) => {
                    // copy the connections vector
                    // FIXME: Why do we need to do this? Cloning the connections here is
                    // almost certainly wrong and means that they might shut down without
                    // us noticing.
                    let mut connections = Vec::<DevtoolsConnection>::new();
                    for connection in self.connections.lock().unwrap().values() {
                        connections.push(connection.clone());
                    }
                    self.handle_network_event(connections, request_id, network_event);
                },
                DevtoolsControlMsg::FromChrome(ChromeToDevtoolsControlMsg::ServerExitMsg) => break,
                DevtoolsControlMsg::FromChrome(
                    ChromeToDevtoolsControlMsg::CollectMemoryReport(chan),
                ) => {
                    perform_memory_report(|ops| {
                        let reports = vec![Report {
                            path: path!["devtools"],
                            kind: ReportKind::ExplicitSystemHeapSize,
                            size: self.size_of(ops),
                        }];
                        chan.send(ProcessReports::new(reports));
                    });
                },
                DevtoolsControlMsg::ClientExited => {
                    if self.connections.lock().unwrap().is_empty() {
                        // Tell every browsing context to stop sending us updates, because we have nowhere to
                        // send them to.
                        for browsing_context_name in self.browsing_contexts.values() {
                            let browsing_context_actor = self
                                .registry
                                .find::<BrowsingContextActor>(browsing_context_name);
                            browsing_context_actor.instruct_script_to_send_live_updates(false);
                        }
                    }
                },
            }
        }

        self.listener.stop();
        // Shut down all active connections
        let mut connections = self.connections.lock().unwrap();
        for connection in connections.values_mut() {
            let _ = connection.shutdown(Shutdown::Both);
        }
        connections.clear();
    }

    fn handle_framerate_tick(&self, actor_name: String, tick: f64) {
        let framerate_actor = self.registry.find::<FramerateActor>(&actor_name);
        framerate_actor.add_tick(tick);
    }

    fn handle_navigate(&mut self, browsing_context_id: BrowsingContextId, state: NavigationState) {
        let Some(browsing_context_name) = self.browsing_contexts.get(&browsing_context_id) else {
            return;
        };
        let browsing_context_actor = self
            .registry
            .find::<BrowsingContextActor>(browsing_context_name);
        let watcher_actor = self
            .registry
            .find::<WatcherActor>(&browsing_context_actor.watcher_name);
        let mut id_map = self.id_map.lock().unwrap();
        let mut connections = self.connections.lock().unwrap();

        match &state {
            NavigationState::Start(url) => {
                watcher_actor.emit_will_navigate(
                    browsing_context_id,
                    url.clone(),
                    &mut connections.values_mut(),
                    &mut id_map,
                );
            },
            NavigationState::Stop(pipeline_id, page_info) => {
                watcher_actor.emit_target_available_or_destroyed(
                    &browsing_context_actor,
                    &self.registry,
                    connections.values_mut(),
                    false,
                );

                let outer_window_id = id_map.outer_window_id(*pipeline_id);
                browsing_context_actor.update_pipeline(
                    *pipeline_id,
                    outer_window_id,
                    page_info.clone(),
                );

                watcher_actor.emit_target_available_or_destroyed(
                    &browsing_context_actor,
                    &self.registry,
                    connections.values_mut(),
                    true,
                );

                // TODO: Correctly destroy targets, we probably need to create new browsing context actors too.
            },
        }
    }

    // We need separate actor representations for each script global that exists;
    // clients can theoretically connect to multiple globals simultaneously.
    // TODO: move this into the root or target modules?
    fn handle_new_global(
        &mut self,
        ids: (BrowsingContextId, PipelineId, Option<WorkerId>, WebViewId),
        script_sender: GenericSender<DevtoolScriptControlMsg>,
        page_info: DevtoolsPageInfo,
    ) {
        let (browsing_context_id, pipeline_id, worker_id, webview_id) = ids;
        let id_map = &mut self.id_map.lock().unwrap();
        let devtools_browser_id = id_map.browser_id(webview_id);
        let devtools_browsing_context_id = id_map.browsing_context_id(browsing_context_id);
        let devtools_outer_window_id = id_map.outer_window_id(pipeline_id);

        let console_name = new_actor_name::<ConsoleActor>();

        let parent_actor = if let Some(id) = worker_id {
            let thread_actor = ThreadActor::register(&self.registry, script_sender.clone(), None);

            let worker_type = if page_info.is_service_worker {
                WorkerType::Service
            } else {
                WorkerType::Dedicated
            };
            let worker_actor = WorkerTargetActor::register(
                &self.registry,
                console_name.clone(),
                thread_actor.name().into(),
                id,
                page_info.url,
                worker_type,
                script_sender,
            );
            let root_actor = self.registry.find::<RootActor>("root");
            if page_info.is_service_worker {
                root_actor
                    .service_workers
                    .borrow_mut()
                    .push(worker_actor.name().into());
            } else {
                root_actor
                    .workers
                    .borrow_mut()
                    .push(worker_actor.name().into());
            }

            self.actor_workers.insert(id, worker_actor.name().into());

            Root::DedicatedWorker(worker_actor.name().into())
        } else {
            self.pipelines.insert(pipeline_id, browsing_context_id);
            let browsing_context_name = self
                .browsing_contexts
                .entry(browsing_context_id)
                .or_insert_with(|| {
                    BrowsingContextActor::register(
                        &self.registry,
                        console_name.clone(),
                        devtools_browser_id,
                        devtools_browsing_context_id,
                        page_info,
                        pipeline_id,
                        devtools_outer_window_id,
                        script_sender.clone(),
                    )
                    .name()
                    .into()
                });
            let browsing_context_actor = self
                .registry
                .find::<BrowsingContextActor>(browsing_context_name);
            browsing_context_actor.handle_new_global(pipeline_id, script_sender);
            if !self.connections.lock().unwrap().is_empty() {
                browsing_context_actor.instruct_pipeline_to_send_live_updates(pipeline_id, true);
            }
            Root::BrowsingContext(browsing_context_name.clone())
        };

        ConsoleActor::register(&self.registry, console_name, parent_actor);
    }

    fn handle_title_changed(&self, pipeline_id: PipelineId, title: String) {
        let browsing_context_id = match self.pipelines.get(&pipeline_id) {
            Some(bc) => bc,
            None => return,
        };
        let browsing_context_name = match self.browsing_contexts.get(browsing_context_id) {
            Some(name) => name,
            None => return,
        };
        let browsing_context_actor = self
            .registry
            .find::<BrowsingContextActor>(browsing_context_name);
        browsing_context_actor.title_changed(pipeline_id, title);
    }

    fn handle_console_resource(
        &mut self,
        pipeline_id: PipelineId,
        worker_id: Option<WorkerId>,
        resource: ConsoleResource,
    ) {
        let console_actor_name = match self.find_console_actor(pipeline_id, worker_id) {
            Some(name) => name,
            None => return,
        };
        let console_actor = self.registry.find::<ConsoleActor>(&console_actor_name);
        let id = worker_id.map_or(UniqueId::Pipeline(pipeline_id), UniqueId::Worker);

        for connection in self.connections.lock().unwrap().values_mut() {
            console_actor.handle_console_resource(
                resource.clone(),
                id.clone(),
                &self.registry,
                connection,
            );
        }
    }

    fn handle_dom_mutation(&mut self, pipeline_id: PipelineId, dom_mutation: DomMutation) {
        let Some(browsing_context_id) = self.pipelines.get(&pipeline_id) else {
            log::warn!("Devtools received notification for unknown pipeline {pipeline_id}");
            return;
        };
        let Some(browsing_context_name) = self.browsing_contexts.get(browsing_context_id) else {
            return;
        };
        let browsing_context_actor = self
            .registry
            .find::<BrowsingContextActor>(browsing_context_name);
        let inspector_actor = self
            .registry
            .find::<InspectorActor>(&browsing_context_actor.inspector_name);
        let walker_actor = self
            .registry
            .find::<WalkerActor>(&inspector_actor.walker_name);

        for connection in self.connections.lock().unwrap().values_mut() {
            let _ = walker_actor.handle_dom_mutation(dom_mutation.clone(), connection);
        }
    }

    fn handle_clear_console(&mut self, pipeline_id: PipelineId, worker_id: Option<WorkerId>) {
        let console_actor_name = match self.find_console_actor(pipeline_id, worker_id) {
            Some(name) => name,
            None => return,
        };
        let console_actor = self.registry.find::<ConsoleActor>(&console_actor_name);
        let id = worker_id.map_or(UniqueId::Pipeline(pipeline_id), UniqueId::Worker);

        for stream in self.connections.lock().unwrap().values_mut() {
            console_actor.send_clear_message(id.clone(), &self.registry, stream);
        }
    }

    fn find_console_actor(
        &self,
        pipeline_id: PipelineId,
        worker_id: Option<WorkerId>,
    ) -> Option<String> {
        if let Some(worker_id) = worker_id {
            let worker_name = self.actor_workers.get(&worker_id)?;
            Some(
                self.registry
                    .find::<WorkerTargetActor>(worker_name)
                    .console_name
                    .clone(),
            )
        } else {
            let browsing_context_id = self.pipelines.get(&pipeline_id)?;
            let browsing_context_name = self.browsing_contexts.get(browsing_context_id)?;
            Some(
                self.registry
                    .find::<BrowsingContextActor>(browsing_context_name)
                    .console_name
                    .clone(),
            )
        }
    }

    fn handle_network_event(
        &mut self,
        connections: Vec<DevtoolsConnection>,
        request_id: Uuid,
        network_event: NetworkEvent,
    ) {
        let browsing_context_id = match &network_event {
            NetworkEvent::HttpRequest(req) => req.browsing_context_id,
            NetworkEvent::HttpRequestUpdate(req) => req.browsing_context_id,
            NetworkEvent::HttpResponse(resp) => resp.browsing_context_id,
            NetworkEvent::SecurityInfo(update) => update.browsing_context_id,
        };

        let Some(browsing_context_name) = self.browsing_contexts.get(&browsing_context_id) else {
            return;
        };

        let network_event_name = match self.actor_requests.get(&request_id) {
            Some(name) => name.clone(),
            None => self.create_network_event_actor(request_id, browsing_context_name.clone()),
        };

        handle_network_event(
            Arc::clone(&self.registry),
            network_event_name,
            connections,
            network_event,
        )
    }

    /// Create a new NetworkEventActor for a given request ID and browsing context name.
    fn create_network_event_actor(
        &mut self,
        request_id: Uuid,
        browsing_context_name: String,
    ) -> String {
        let resource_id = self.next_resource_id;
        self.next_resource_id += 1;

        let network_event_actor =
            NetworkEventActor::register(&self.registry, resource_id, browsing_context_name);

        self.actor_requests
            .insert(request_id, network_event_actor.name().into());

        network_event_actor.name().into()
    }

    fn handle_create_source_actor(
        &mut self,
        script_sender: GenericSender<DevtoolScriptControlMsg>,
        pipeline_id: PipelineId,
        source_info: SourceInfo,
    ) {
        let source_content = source_info
            .content
            .or_else(|| self.registry.inline_source_content(pipeline_id));
        let source_actor = SourceActor::register(
            &self.registry,
            pipeline_id,
            source_info.url,
            source_content,
            source_info.content_type,
            source_info.spidermonkey_id,
            source_info.introduction_type,
            script_sender,
        );
        let source_form = self
            .registry
            .find::<SourceActor>(source_actor.name())
            .source_form();

        if let Some(worker_id) = source_info.worker_id {
            let Some(worker_name) = self.actor_workers.get(&worker_id) else {
                return;
            };

            let thread_actor_name = self
                .registry
                .find::<WorkerTargetActor>(worker_name)
                .thread_name
                .clone();
            let thread_actor = self.registry.find::<ThreadActor>(&thread_actor_name);

            thread_actor.source_manager.add_source(source_actor.name());

            let worker_actor = self.registry.find::<WorkerTargetActor>(worker_name);

            for stream in self.connections.lock().unwrap().values_mut() {
                worker_actor.resource_array(
                    &source_form,
                    "source".into(),
                    ResourceArrayType::Available,
                    stream,
                );
            }
        } else {
            let Some(browsing_context_id) = self.pipelines.get(&pipeline_id) else {
                return;
            };
            let Some(browsing_context_name) = self.browsing_contexts.get(browsing_context_id)
            else {
                return;
            };

            // Notify browsing context about the new source
            let browsing_context_actor = self
                .registry
                .find::<BrowsingContextActor>(browsing_context_name);

            let thread_actor = self
                .registry
                .find::<ThreadActor>(&browsing_context_actor.thread_name);
            thread_actor.source_manager.add_source(source_actor.name());

            for stream in self.connections.lock().unwrap().values_mut() {
                browsing_context_actor.resource_array(
                    &source_form,
                    "source".into(),
                    ResourceArrayType::Available,
                    stream,
                );
            }
        }
    }

    fn handle_update_source_content(&mut self, pipeline_id: PipelineId, source_content: String) {
        for source_name in self.registry.source_actor_names_for_pipeline(pipeline_id) {
            let source_actor = self.registry.find::<SourceActor>(&source_name);
            let mut content = source_actor.content.borrow_mut();
            if content.is_none() {
                *content = Some(source_content.clone());
            }
        }

        // Store the source content separately for any future source actors that get created *after* we finish parsing
        // the HTML. For example, adding an `import` to an inline module script can delay it until after parsing.
        self.registry
            .set_inline_source_content(pipeline_id, source_content);
    }

    fn handle_debugger_pause(
        &mut self,
        pipeline_id: PipelineId,
        frame_offset: FrameOffset,
        pause_reason: PauseReason,
    ) {
        let Some(browsing_context_name) = self
            .pipelines
            .get(&pipeline_id)
            .and_then(|id| self.browsing_contexts.get(id))
        else {
            return;
        };

        let browsing_context_actor = self
            .registry
            .find::<BrowsingContextActor>(browsing_context_name);
        let thread_actor = self
            .registry
            .find::<ThreadActor>(&browsing_context_actor.thread_name);

        let pause_name = PauseActor::register(&self.registry).name().into();

        let frame_actor = self.registry.find::<FrameActor>(&frame_offset.actor);
        frame_actor.set_offset(frame_offset.column, frame_offset.line);

        let msg = ThreadInterruptedReply {
            from: thread_actor.name().into(),
            type_: "paused".to_owned(),
            actor: pause_name,
            frame: frame_actor.encode(&self.registry),
            why: pause_reason,
        };

        for stream in self.connections.lock().unwrap().values_mut() {
            let _ = stream.write_json_packet(&msg);
        }
    }

    fn handle_create_frame_actor(
        &mut self,
        result_sender: GenericSender<String>,
        pipeline_id: PipelineId,
        frame: FrameInfo,
    ) {
        let Some(browsing_context_id) = self.pipelines.get(&pipeline_id) else {
            return;
        };
        let Some(browsing_context_name) = self.browsing_contexts.get(browsing_context_id) else {
            return;
        };
        let browsing_context_actor = self
            .registry
            .find::<BrowsingContextActor>(browsing_context_name);
        let thread_actor = self
            .registry
            .find::<ThreadActor>(&browsing_context_actor.thread_name);

        let source_name = match thread_actor
            .source_manager
            .find_source(&self.registry, &frame.url)
        {
            Some(source_actor) => source_actor.name().into(),
            None => {
                warn!("No DevTools source actor found for frame");
                return;
            },
        };

        let frame_actor = FrameActor::register(&self.registry, source_name, frame);

        let _ = result_sender.send(frame_actor.name().into());
    }

    fn handle_create_object_actor(
        &mut self,
        result_sender: GenericSender<String>,
        value: DebuggerValue,
    ) {
        let DebuggerValue::ObjectValue {
            actor,
            class,
            own_property_length,
            preview,
            prototype,
        } = value
        else {
            return;
        };

        let object_actor = ObjectActor::register(
            &self.registry,
            actor,
            class,
            own_property_length,
            preview.map(|preview| *preview),
            prototype.map(|prototype| *prototype),
        );
        let _ = result_sender.send(object_actor);
    }

    fn handle_create_environment_actor(
        &mut self,
        result_sender: GenericSender<String>,
        environment_info: EnvironmentInfo,
        parent: Option<String>,
        actor: Option<String>,
    ) {
        let environment_name =
            EnvironmentActor::register_or_update(&self.registry, environment_info, parent, actor);
        let _ = result_sender.send(environment_name);
    }
}

// Bound the number of untrusted clients consuming threads or waiting for authorization.
const DEVTOOLS_MAX_CLIENTS: usize = 32;
const DEVTOOLS_AUTH_WORKERS: usize = 4;
const DEVTOOLS_PENDING_CLIENTS: usize = 4;
const DEVTOOLS_APPROVAL_TIMEOUT: Duration = Duration::from_secs(30);

fn start_devtools_authorization(
    embedder: EmbedderProxy,
    token: String,
    sender: Sender<DevtoolsControlMsg>,
    stopping: Arc<AtomicBool>,
) -> Sender<TcpStream> {
    let (clients, pending) = bounded(DEVTOOLS_PENDING_CLIENTS);
    let approval_in_progress = Arc::new(Mutex::new(()));
    let token: Arc<str> = token.into();

    for _ in 0..DEVTOOLS_AUTH_WORKERS {
        let (pending, embedder, token, sender, approval_in_progress) = (
            pending.clone(),
            embedder.clone(),
            token.clone(),
            sender.clone(),
            approval_in_progress.clone(),
        );
        let stopping = stopping.clone();
        if let Err(error) = thread::Builder::new()
            .name("DevtoolsAuthorization".to_owned())
            .spawn(move || {
                while let Ok(mut stream) = pending.recv() {
                    if stopping.load(Ordering::Acquire) {
                        break;
                    }
                    if allow_devtools_client(
                        &mut stream,
                        &embedder,
                        &token,
                        &approval_in_progress,
                        &stopping,
                        DEVTOOLS_APPROVAL_TIMEOUT,
                    ) && !stopping.load(Ordering::Acquire) &&
                        sender
                            .send(DevtoolsControlMsg::FromChrome(
                                ChromeToDevtoolsControlMsg::AddClient(stream),
                            ))
                            .is_err()
                    {
                        break;
                    }
                }
            })
        {
            warn!("Could not start DevTools authorization worker: {error}");
        }
    }

    clients
}

fn allow_devtools_client(
    stream: &mut TcpStream,
    embedder: &EmbedderProxy,
    token: &str,
    approval_in_progress: &Mutex<()>,
    stopping: &AtomicBool,
    approval_timeout: Duration,
) -> bool {
    let payload = format!(r#"{{"auth_token":"{token}"}}"#);
    let frame = format!("{}:{payload}", payload.len());
    let mut buf = vec![0; frame.len()];
    let timeout = Duration::from_millis(500);
    let deadline = Instant::now() + timeout;
    if stream.set_read_timeout(Some(timeout)).is_err() {
        return false;
    }
    loop {
        match stream.peek(&mut buf) {
            Ok(0) => return false,
            Ok(len) if len == buf.len() => {
                if bool::from(frame.as_bytes().ct_eq(&buf)) {
                    return stream.read_exact(&mut buf).is_ok() &&
                        stream.set_read_timeout(None).is_ok();
                }
                break;
            },
            Ok(_) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return false;
                }
                thread::sleep(remaining.min(Duration::from_millis(5)));
            },
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            },
            Err(_) => return false,
        }
    }
    if stream.set_read_timeout(None).is_err() || stream.set_nonblocking(true).is_err() {
        return false;
    }

    // Only one client may hold an approval request. Token-based authorization can continue
    // independently, and other clients can retry once the pending request completes.
    let Ok(_approval) = approval_in_progress.try_lock() else {
        return false;
    };
    let Ok(peer) = stream.peer_addr() else {
        return false;
    };
    let Some((request_sender, request_receiver)) = generic_channel::channel() else {
        return false;
    };
    if stopping.load(Ordering::Acquire) {
        return false;
    }
    let id = DevtoolsConnectionId::issue();
    embedder.send(EmbedderMsg::RequestDevtoolsConnection(
        id,
        peer,
        request_sender,
    ));
    let deadline = Instant::now() + approval_timeout;
    let authorized = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stopping.load(Ordering::Acquire) {
            break false;
        }
        // A client can receive TCP connection confirmation after the initial token
        // window. It may still authenticate while the embedder is considering permission.
        match stream.peek(&mut buf) {
            Ok(0) => break false,
            Ok(len) if len == buf.len() && bool::from(frame.as_bytes().ct_eq(&buf)) => {
                break stream.read_exact(&mut buf).is_ok() && stream.set_nonblocking(false).is_ok();
            },
            Ok(_) => {},
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {},
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break false,
        }
        match request_receiver.try_recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(decision) => {
                break matches!(decision, AllowOrDeny::Allow) &&
                    stream.set_nonblocking(false).is_ok();
            },
            Err(generic_channel::TryReceiveError::Empty) => {},
            Err(_) => break false,
        }
    };
    drop(request_receiver);
    // Publish dismissal before another worker can acquire the approval lock.
    embedder.send(EmbedderMsg::DismissDevtoolsConnection(id));
    authorized
}

/// Process the input from a single devtools client until EOF.
fn handle_client(
    registry: Arc<ActorRegistry>,
    mut stream: DevtoolsConnection,
    stream_id: StreamId,
    connections: Arc<Mutex<FxHashMap<StreamId, DevtoolsConnection>>>,
    sender: Sender<DevtoolsControlMsg>,
) {
    loop {
        match stream.read_json_packet() {
            Ok(Some(json_packet)) => {
                let Some(message) = json_packet.as_object() else {
                    log::warn!("DevTools client sent a non-object packet");
                    let _ = stream.shutdown(Shutdown::Both);
                    break;
                };
                if registry
                    .handle_message(message, &mut stream, stream_id)
                    .is_err()
                {
                    log::error!("Devtools actor stopped responding");
                    let _ = stream.shutdown(Shutdown::Both);
                    break;
                }
            },
            Ok(None) => {
                log::info!("Devtools connection closed");
                break;
            },
            Err(err_msg) => {
                log::error!("Failed to read message from devtools client: {}", err_msg);
                break;
            },
        }
    }

    connections.lock().unwrap().remove(&stream_id);
    let _ = sender.send(DevtoolsControlMsg::ClientExited);

    registry.cleanup(stream_id);
}

/// <https://searchfox.org/mozilla-central/source/devtools/server/actors/object/utils.js#148>
pub(crate) fn debugger_value_to_json(registry: &ActorRegistry, value: DebuggerValue) -> Value {
    let mut v = Map::new();
    match value {
        DebuggerValue::VoidValue => {
            v.insert("type".to_owned(), Value::String("undefined".to_owned()));
            Value::Object(v)
        },
        DebuggerValue::NullValue(uninitialized) => {
            v.insert("type".to_owned(), Value::String("null".to_owned()));
            if uninitialized {
                v.insert("uninitialized".to_owned(), Value::Bool(true));
            }
            Value::Object(v)
        },
        DebuggerValue::BooleanValue(boolean) => Value::Bool(boolean),
        DebuggerValue::NumberValue(val) => {
            if val.is_nan() {
                v.insert("type".to_owned(), Value::String("NaN".to_owned()));
                Value::Object(v)
            } else if val.is_infinite() {
                if val < 0. {
                    v.insert("type".to_owned(), Value::String("-Infinity".to_owned()));
                } else {
                    v.insert("type".to_owned(), Value::String("Infinity".to_owned()));
                }
                Value::Object(v)
            } else if val == 0. && val.is_sign_negative() {
                v.insert("type".to_owned(), Value::String("-0".to_owned()));
                Value::Object(v)
            } else {
                Value::Number(Number::from_f64(val).unwrap())
            }
        },
        DebuggerValue::StringValue(str) => Value::String(str),
        DebuggerValue::ObjectValue {
            actor,
            class,
            own_property_length,
            preview,
            prototype,
        } => {
            let object_name = ObjectActor::register(
                registry,
                actor,
                class,
                own_property_length,
                preview.map(|preview| *preview),
                prototype.map(|prototype| *prototype),
            );
            let object_msg = registry.encode::<ObjectActor, _>(&object_name);
            let value = serde_json::to_value(object_msg).unwrap_or_default();
            Value::Object(value.as_object().cloned().unwrap_or_default())
        },
    }
}

/// Port of Firefox's `getConsoleTableMessageItems`.
fn console_table_items(
    registry: &ActorRegistry,
    value: &DebuggerValue,
    load_sub_properties: bool,
) -> Option<Map<String, Value>> {
    let DebuggerValue::ObjectValue {
        preview: Some(preview),
        ..
    } = value
    else {
        return None;
    };

    let mut items = Map::new();
    if let Some(array_items) = &preview.items {
        // isArray(grip) -> ignoreNonIndexedProperties: only indices, no `length`.
        for (index, item) in array_items.iter().enumerate() {
            items.insert(
                index.to_string(),
                table_descriptor(registry, item, load_sub_properties, true, true, true),
            );
        }
    } else if let Some(entries) = &preview.entries {
        // Map -> enumEntries()
        for (index, (key, value)) in entries.iter().enumerate() {
            let mut entry_preview = Map::new();
            entry_preview.insert(
                "key".to_owned(),
                debugger_value_to_json(registry, key.clone()),
            );
            entry_preview.insert(
                "value".to_owned(),
                debugger_value_to_json(registry, value.clone()),
            );

            let mut entry = Map::new();
            entry.insert("type".to_owned(), Value::String("mapEntry".to_owned()));
            entry.insert("preview".to_owned(), Value::Object(entry_preview));

            items.insert(
                index.to_string(),
                serde_json::to_value(ObjectPropertyDescriptor {
                    value: Value::Object(entry),
                    configurable: Some(false),
                    enumerable: true,
                    writable: Some(false),
                    is_accessor: None,
                })
                .unwrap(),
            );
        }
    } else if let Some(properties) = &preview.own_properties {
        for property in properties {
            items.insert(
                property.name.clone(),
                table_descriptor(
                    registry,
                    &property.value,
                    load_sub_properties,
                    property.configurable,
                    property.enumerable,
                    property.writable,
                ),
            );
        }
    }

    Some(items)
}

fn table_descriptor(
    registry: &ActorRegistry,
    value: &DebuggerValue,
    load_sub_properties: bool,
    configurable: bool,
    enumerable: bool,
    writable: bool,
) -> Value {
    let mut grip = debugger_value_to_json(registry, value.clone());

    // "We need to load sub-properties as well to render the table in a nice way."
    // Firefox only goes one level deep.
    if load_sub_properties &&
        let Some(sub_properties) = console_table_items(registry, value, false) &&
        let Some(grip_object) = grip.as_object_mut()
    {
        grip_object.insert("ownProperties".to_owned(), Value::Object(sub_properties));
    }

    serde_json::to_value(ObjectPropertyDescriptor {
        value: grip,
        configurable: Some(configurable),
        enumerable,
        writable: Some(writable),
        is_accessor: None,
    })
    .unwrap()
}

#[cfg(test)]
mod devtools_authorization_tests {
    use std::io::Write;

    use embedder_traits::EventLoopWaker;

    use super::*;

    struct NoopWaker;

    impl EventLoopWaker for NoopWaker {
        fn clone_box(&self) -> Box<dyn EventLoopWaker> {
            Box::new(Self)
        }

        fn wake(&self) {}
    }

    #[test]
    fn server_exit_releases_port_clients_and_pending_approval() {
        let timeout = Duration::from_secs(4);
        let (embedder_sender, embedder) = unbounded();
        let (control, messages) = unbounded();
        let server = DevtoolsInstance::listen_at(
            "127.0.0.1:0".parse().unwrap(),
            control.clone(),
            messages,
            EmbedderProxy {
                sender: embedder_sender,
                event_loop_waker: Box::new(NoopWaker),
            },
        )
        .unwrap();
        let EmbedderMsg::OnDevtoolsStarted(Ok(port), token) =
            embedder.recv_timeout(timeout).unwrap()
        else {
            panic!("server did not start");
        };
        let address = (Ipv4Addr::LOCALHOST, port);
        let (done, stopped) = bounded(1);
        thread::spawn(move || {
            server.run();
            done.send(()).unwrap();
        });
        let mut peer = TcpStream::connect(address).unwrap();
        peer.set_read_timeout(Some(timeout)).unwrap();
        let EmbedderMsg::RequestDevtoolsConnection(first, _, first_approval) =
            embedder.recv_timeout(timeout).unwrap()
        else {
            panic!("expected approval before the delayed token");
        };
        let payload = format!(r#"{{"auth_token":"{token}"}}"#);
        let frame = format!("{}:{payload}", payload.len());
        peer.write_all(frame.as_bytes()).unwrap();
        let greeting = protocol::read_json_packet_from(&peer).unwrap().unwrap();
        assert_eq!(greeting["from"], "root");
        assert!(matches!(
            embedder.recv_timeout(timeout).unwrap(),
            EmbedderMsg::DismissDevtoolsConnection(id) if id == first
        ));
        assert!(first_approval.send(AllowOrDeny::Allow).is_err());
        let mut pending = TcpStream::connect(address).unwrap();
        pending.set_read_timeout(Some(timeout)).unwrap();
        let EmbedderMsg::RequestDevtoolsConnection(second, _, approval) =
            embedder.recv_timeout(timeout).unwrap()
        else {
            panic!("expected a pending approval");
        };
        assert_ne!(first, second);
        control
            .send(DevtoolsControlMsg::FromChrome(
                ChromeToDevtoolsControlMsg::ServerExitMsg,
            ))
            .unwrap();
        stopped.recv_timeout(timeout).unwrap();
        assert!(TcpStream::connect(address).is_err());
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert_eq!(pending.read(&mut [0]).unwrap(), 0);
        assert!(matches!(
            embedder.recv_timeout(timeout).unwrap(),
            EmbedderMsg::DismissDevtoolsConnection(id) if id == second
        ));
        assert!(approval.send(AllowOrDeny::Allow).is_err());
    }

    #[test]
    fn token_client_can_connect_while_another_client_waits_for_approval() {
        let (embedder_sender, embedder_receiver) = unbounded();
        let (authorized_sender, authorized_receiver) = unbounded();
        let token = "test-token".to_owned();
        let pending = start_devtools_authorization(
            EmbedderProxy {
                sender: embedder_sender,
                event_loop_waker: Box::new(NoopWaker),
            },
            token.clone(),
            authorized_sender,
            Arc::new(AtomicBool::new(false)),
        );
        let timeout = Duration::from_secs(3);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let _first_client = TcpStream::connect(address).unwrap();
        pending.send(listener.accept().unwrap().0).unwrap();
        let EmbedderMsg::RequestDevtoolsConnection(first, peer, approval) =
            embedder_receiver.recv_timeout(timeout).unwrap()
        else {
            panic!("expected an approval request");
        };
        assert!(peer.ip().is_loopback());

        let mut second_client = TcpStream::connect(address).unwrap();
        let second_client_address = second_client.local_addr().unwrap();
        let payload = format!(r#"{{"auth_token":"{token}"}}"#);
        let frame = format!("{}:{payload}", payload.len());
        second_client.write_all(&frame.as_bytes()[..3]).unwrap();
        pending.send(listener.accept().unwrap().0).unwrap();
        thread::sleep(Duration::from_millis(30));
        second_client.write_all(&frame.as_bytes()[3..]).unwrap();

        let DevtoolsControlMsg::FromChrome(ChromeToDevtoolsControlMsg::AddClient(accepted)) =
            authorized_receiver.recv_timeout(timeout).unwrap()
        else {
            panic!("expected an authenticated connection");
        };
        assert_eq!(accepted.peer_addr().unwrap(), second_client_address);
        approval.send(AllowOrDeny::Deny).unwrap();
        assert!(matches!(
            embedder_receiver.recv_timeout(timeout).unwrap(),
            EmbedderMsg::DismissDevtoolsConnection(id) if id == first
        ));
    }

    #[test]
    fn expired_devtools_decision_cannot_authorize_the_next_connection() {
        let (sender, events) = unbounded();
        let embedder = EmbedderProxy {
            sender,
            event_loop_waker: Box::new(NoopWaker),
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let timeout = Duration::from_secs(5);
        let worker = thread::spawn(move || {
            let approval = Mutex::new(());
            let stopping = AtomicBool::new(false);
            [Duration::from_millis(100), timeout].map(|limit| {
                let (mut socket, _) = listener.accept().unwrap();
                allow_devtools_client(
                    &mut socket,
                    &embedder,
                    "test-token",
                    &approval,
                    &stopping,
                    limit,
                )
            })
        });
        let _first = TcpStream::connect(address).unwrap();
        let EmbedderMsg::RequestDevtoolsConnection(first, _, old_reply) =
            events.recv_timeout(timeout).unwrap()
        else {
            panic!("missing first prompt");
        };
        assert!(
            matches!(events.recv_timeout(timeout).unwrap(), EmbedderMsg::DismissDevtoolsConnection(id) if id == first)
        );
        let _second = TcpStream::connect(address).unwrap();
        let EmbedderMsg::RequestDevtoolsConnection(second, _, live_reply) =
            events.recv_timeout(timeout).unwrap()
        else {
            panic!("missing second prompt");
        };
        assert_ne!(first, second);
        assert!(old_reply.send(AllowOrDeny::Allow).is_err());
        live_reply.send(AllowOrDeny::Allow).unwrap();
        assert!(
            matches!(events.recv_timeout(timeout).unwrap(), EmbedderMsg::DismissDevtoolsConnection(id) if id == second)
        );
        assert_eq!(worker.join().unwrap(), [false, true]);
    }
}

use super::*;
use crate::projection::{notification, tool_id};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use std::{collections::VecDeque, sync::Weak, time::Duration};
use tokio::{
    sync::Semaphore,
    time::{Instant, Interval, MissedTickBehavior},
};
use v2::SessionUpdate as Update;

const FOREGROUND: &str = "session.exec.foreground";
const OUTPUT: &str = "session.exec.output";
pub(super) const METHODS: [&str; 2] = [FOREGROUND, OUTPUT];
const PERIOD: Duration = Duration::from_secs(1);
const READS: usize = 16;
const COMMAND_BYTES: usize = 4 * 1024;
const TEXT_BYTES: usize = 2 * 1024;
const TERMINAL_BYTES: usize = 16 * 1024;
pub(crate) const PREVIEW_BYTES: usize = 64 * 1024;

pub(super) fn supported(methods: &HashSet<String>) -> bool {
    METHODS.iter().all(|name| methods.contains(*name))
}

#[derive(Deserialize)]
struct Foreground {
    tasks: Vec<Task>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Task {
    request_id: String,
    call_id: String,
    task_id: String,
}

#[derive(Deserialize)]
struct Output {
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Read<'a> {
    #[serde(flatten)]
    target: Target<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<&'a str>,
}

#[derive(Default)]
pub(super) struct Samples {
    view: Option<Arc<()>>,
    foreground: HashMap<String, String>,
    pub(super) sent: HashMap<String, (Instant, String)>,
}

#[derive(Clone, Hash, Eq, PartialEq)]
struct Key {
    session: String,
    branch: String,
    task: Option<String>,
}

struct Request {
    key: Key,
    view: Weak<()>,
    generation: u64,
    card: Option<String>,
}

pub(super) struct Reply {
    request: Request,
    result: Result<Value, Error>,
}

pub(super) struct Sampler {
    clock: Interval,
    enabled: bool,
    permits: Arc<Semaphore>,
    queue: VecDeque<Request>,
    active: HashSet<Key>,
    reads: FuturesUnordered<BoxFuture<'static, Reply>>,
}

impl Session {
    fn commands(&self, protocol: &ProtocolVersion) -> HashMap<String, Option<String>> {
        if *protocol == ProtocolVersion::V2 {
            self.v2
                .tools
                .commands(&self.projection.branch, &self.v2.delivery.shown)
        } else {
            self.projection
                .commands
                .iter()
                .filter(|(card, task)| {
                    task.is_some()
                        || self.chain.as_ref().is_some_and(|(_, shown)| {
                            shown.contains_key(&acp::ToolCallId::new((*card).clone()))
                        })
                })
                .map(|(card, task)| (card.clone(), task.clone()))
                .collect()
        }
    }

    fn ready_for_preview(&self) -> bool {
        self.v2.switching.is_none()
            && self.removal.is_none()
            && self.recovery.is_none()
            && supported(&self.config.methods)
    }
}

impl Gateway {
    fn preview_allowed(&self, id: &str) -> bool {
        !self.recovering
            && self.rpc.ready()
            && !self.resumes.contains_key(id)
            && !self.closing.contains_key(id)
    }

    fn preview_commands(&self, id: &str, session: &Session) -> HashMap<String, Option<String>> {
        let mut commands = session.commands(&self.protocol);
        for interaction in self.interactions.values().filter(|i| i.session == id) {
            if let Some((_, card)) = interaction
                .approval
                .as_ref()
                .and_then(crate::interaction::Approval::source_tool)
            {
                commands.remove(&card);
            }
        }
        let branch = &session.projection.branch;
        if let Some(batch) = session.v2.live.batch(branch) {
            for call in &batch.calls {
                if call.phase != dim_agent_types::ToolLivePhase::Active {
                    let card = tool_id(branch, &batch.request_id, &call.call_id);
                    if matches!(commands.get(&card), Some(None)) {
                        commands.remove(&card);
                    }
                }
            }
        }
        commands
    }
}

impl Sampler {
    pub(super) fn new() -> Self {
        let mut clock = tokio::time::interval(PERIOD);
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self {
            clock,
            enabled: false,
            permits: Arc::new(Semaphore::new(READS)),
            queue: VecDeque::new(),
            active: HashSet::new(),
            reads: FuturesUnordered::new(),
        }
    }

    pub(super) fn synchronize(&mut self, gateway: &mut Gateway) {
        self.enabled = false;
        for (id, slot) in &mut gateway.sessions {
            let Slot::Ready(s) = slot else { continue };
            if !gateway.recovering
                && !gateway.resumes.contains_key(id)
                && !gateway.closing.contains_key(id)
                && s.ready_for_preview()
            {
                self.enabled = true;
            } else if s.samples.view.is_some() {
                s.samples = Samples::default();
            }
        }
        while !self.queue.is_empty() {
            let Ok(permit) = self.permits.clone().try_acquire_owned() else {
                break;
            };
            let request = self.queue.pop_front().unwrap();
            let key = &request.key;
            let Some(Slot::Ready(s)) = gateway.sessions.get(&key.session) else {
                continue;
            };
            if !request.current(gateway, s) || !self.active.insert(key.clone()) {
                continue;
            }
            let rpc = gateway.rpc.clone();
            let generation = request.generation;
            self.reads.push(Box::pin(async move {
                let _permit = permit;
                let key = &request.key;
                let params = Read {
                    target: Target {
                        session_id: &key.session,
                        branch_id: &key.branch,
                    },
                    task_id: key.task.as_deref(),
                };
                let method = if key.task.is_some() {
                    OUTPUT
                } else {
                    FOREGROUND
                };
                let result = match encode_native(params) {
                    Ok(params) => rpc.call_at(generation, method, params).await,
                    Err(error) => Err(error),
                };
                Reply { request, result }
            }));
        }
    }

    pub(super) async fn next(&mut self) -> Option<Reply> {
        tokio::select! {
            _ = self.clock.tick(), if self.enabled => None,
            reply = self.reads.next(), if !self.reads.is_empty() => reply,
            else => std::future::pending().await,
        }
    }

    fn schedule(&mut self, gateway: &mut Gateway, id: &str, discovered: Option<Foreground>) {
        let Some(Slot::Ready(s)) = gateway.sessions.get(id) else {
            return;
        };
        if !gateway.preview_allowed(id) || !s.ready_for_preview() {
            return;
        }
        let mut commands = gateway.preview_commands(id, s);
        let Some(Slot::Ready(s)) = gateway.sessions.get_mut(id) else {
            unreachable!()
        };
        let branch = &s.projection.branch;
        let samples = &mut s.samples;
        samples
            .foreground
            .retain(|card, _| matches!(commands.get(card), Some(None)));
        samples.sent.retain(|card, _| commands.contains_key(card));
        let mut discover = discovered.is_none();
        if let Some(reply) = discovered {
            let mut found = HashMap::new();
            for task in reply.tasks {
                let card = tool_id(branch, &task.request_id, &task.call_id);
                if matches!(commands.get(&card), Some(None))
                    && !samples.foreground.contains_key(&card)
                {
                    samples
                        .foreground
                        .insert(card.clone(), task.task_id.clone());
                    found.insert(card, Some(task.task_id));
                }
            }
            commands = found;
        }
        for (card, task) in commands {
            let task = task.or_else(|| samples.foreground.get(&card).cloned());
            if task.is_none() && !std::mem::take(&mut discover) {
                continue;
            }
            let card = task.as_ref().map(|_| card);
            let key = Key {
                session: id.into(),
                branch: branch.clone(),
                task,
            };
            if !self.active.contains(&key) && !self.queue.iter().any(|r| r.key == key) {
                self.queue.push_back(Request {
                    key,
                    card,
                    view: Arc::downgrade(samples.view.get_or_insert_default()),
                    generation: gateway.rpc.generation(),
                });
            }
        }
    }

    pub(super) fn apply(
        &mut self,
        gateway: &mut Gateway,
        reply: Option<Reply>,
    ) -> Result<(), Error> {
        let Some(Reply { request, result }) = reply else {
            self.queue.retain(|r| r.view.strong_count() > 0);
            for id in gateway.sessions.keys().cloned().collect::<Vec<_>>() {
                self.schedule(gateway, &id, None);
            }
            return Ok(());
        };
        self.active.remove(&request.key);
        let id = &request.key.session;
        let Some(Slot::Ready(s)) = gateway.sessions.get(id) else {
            return Ok(());
        };
        if !request.current(gateway, s) {
            return Ok(());
        }
        let (Some(card), Some(task)) = (&request.card, &request.key.task) else {
            if let Ok(list) = result.and_then(decode_native) {
                self.schedule(gateway, id, Some(list));
            }
            return Ok(());
        };
        let Some(Slot::Ready(s)) = gateway.sessions.get_mut(id) else {
            unreachable!()
        };
        let samples = &mut s.samples;
        let Ok(Output { text }) = result.and_then(decode_native) else {
            if gateway.protocol == ProtocolVersion::V2 {
                samples.sent.remove(card);
            }
            return Ok(());
        };
        let v2 = gateway.protocol == ProtocolVersion::V2;
        let text = tail(&text, if v2 { TERMINAL_BYTES } else { TEXT_BYTES });
        let last = samples.sent.get(card);
        if text.is_empty() {
            if v2 {
                samples.sent.remove(card);
            }
            return Ok(());
        }
        if last.is_some_and(|(at, old)| old == text || !v2 && at.elapsed() < PERIOD) {
            return Ok(());
        }
        let outbox = &gateway.outbox;
        let sent = if v2 {
            let terminal = terminal_id(&request.key.branch, task);
            let mut updates = Vec::new();
            let shown = &mut s.v2.delivery.shown;
            let first = !shown.terminals.contains_key(card);
            let Some((_, call)) = shown.card(card) else {
                return Ok(());
            };
            let update = output(
                &terminal,
                last.map(|(_, t)| t.as_str()),
                text,
                first.then_some(call),
            );
            updates.push(encode_native(v2::UpdateSessionNotification::new(
                id.as_str(),
                update,
            ))?);
            if first {
                let mut patch = v2::ToolCallUpdate::new(call.tool_call_id.clone());
                patch.content = call.content.clone();
                reference(&mut patch, &terminal);
                updates.push(encode_native(v2::UpdateSessionNotification::new(
                    id.as_str(),
                    Update::ToolCallUpdate(patch),
                ))?);
            }
            let sent = outbox.preview(&gateway.cx, updates)?;
            if first && sent {
                shown.terminals.insert(
                    card.clone(),
                    resume::ShownTerminal {
                        id: terminal,
                        exited: false,
                    },
                );
                s.v2.tools.previewed(card, task);
            }
            sent
        } else {
            let content = acp::ContentBlock::Text(acp::TextContent::new(text));
            let fields = acp::ToolCallUpdateFields::new().content(vec![content.into()]);
            let update =
                acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(card.clone(), fields));
            outbox.preview(&gateway.cx, vec![notification(id, update)])?
        };
        if sent {
            samples
                .sent
                .insert(card.clone(), (Instant::now(), text.to_owned()));
        } else if v2 {
            samples.sent.remove(card);
        }
        Ok(())
    }
}

impl Request {
    fn current(&self, gateway: &Gateway, s: &Session) -> bool {
        if !gateway.preview_allowed(&self.key.session)
            || !s.ready_for_preview()
            || s.projection.branch != self.key.branch
            || self.view.upgrade().is_none()
            || self.generation != gateway.rpc.generation()
        {
            return false;
        }
        let commands = gateway.preview_commands(&self.key.session, s);
        match &self.card {
            Some(card) => commands.get(card).is_some_and(|task| {
                task.as_ref().or_else(|| s.samples.foreground.get(card)) == self.key.task.as_ref()
            }),
            None => commands
                .iter()
                .any(|(card, task)| task.is_none() && !s.samples.foreground.contains_key(card)),
        }
    }
}

pub(super) fn terminal_id(branch: &str, task: &str) -> v2::TerminalId {
    v2::TerminalId::new(serde_json::to_string(&(branch, task)).expect("string pair"))
}

fn tail(text: &str, max: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(max))..]
}

fn command(call: &v2::ToolCallUpdate) -> Option<String> {
    let text = call
        .raw_input
        .value()
        .and_then(|input| crate::projection::argument(input, "command"))
        .or_else(|| call.title.value().map(String::as_str))
        .unwrap_or("exec");
    (text.len() <= COMMAND_BYTES).then(|| text.to_owned())
}

fn output(
    id: &v2::TerminalId,
    previous: Option<&str>,
    text: &str,
    first: Option<&v2::ToolCallUpdate>,
) -> Update {
    if first.is_none()
        && let Some(added) = previous.and_then(|p| text.strip_prefix(p))
    {
        return Update::TerminalOutputChunk(v2::TerminalOutputChunk::new(
            id.clone(),
            STANDARD.encode(added),
        ));
    }
    let mut update =
        v2::TerminalUpdate::new(id.clone()).output(v2::TerminalOutput::new(STANDARD.encode(text)));
    if let Some(command) = first.and_then(command) {
        update = update.command(command);
    }
    Update::TerminalUpdate(update)
}

fn reference(patch: &mut v2::ToolCallUpdate, terminal: &v2::TerminalId) {
    let mut content = std::mem::take(&mut patch.content)
        .take()
        .unwrap_or_default();
    content.push(v2::ToolCallContent::Terminal(v2::Terminal::new(
        terminal.clone(),
    )));
    patch.content = MaybeUndefined::Value(content);
}

#[derive(Clone, Default)]
pub(super) struct Outcome {
    status: v2::TerminalExitStatus,
    preview: Option<String>,
}

impl Outcome {
    pub(super) fn from_result(result: &dim_agent_types::ToolResult, task: Option<&str>) -> Self {
        if let Some(task) = task
            && let Some(data) = &result.structured_content
            && data
                .get("taskId")
                .and_then(Value::as_str)
                .is_none_or(|id| id == task)
        {
            return Self {
                status: v2::TerminalExitStatus::new()
                    .exit_code(data.get("exitCode").and_then(Value::as_i64))
                    .signal(
                        data.get("signal")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    ),
                preview: data
                    .get("preview")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| tail(s, TERMINAL_BYTES).to_owned()),
            };
        }
        let mut status = v2::TerminalExitStatus::new();
        if let Some(
            [
                dim_agent_types::ToolEffect::CommandRun {
                    exit_code, signal, ..
                },
            ],
        ) = result.effects.as_deref()
        {
            status = status
                .exit_code(exit_code.map(i64::from))
                .signal(signal.clone());
        }
        Self {
            status,
            preview: None,
        }
    }
}

#[derive(Clone)]
pub(super) struct Display {
    id: v2::TerminalId,
    command: Option<String>,
    outcome: Option<Outcome>,
}

impl Display {
    pub(super) fn new(
        branch: &str,
        task: &str,
        call: &v2::ToolCallUpdate,
        outcome: Option<Outcome>,
    ) -> Self {
        Self {
            id: terminal_id(branch, task),
            command: command(call),
            outcome,
        }
    }

    pub(super) fn bytes(&self) -> usize {
        self.command.as_deref().map_or(0, str::len)
            + self.id.0.len()
            + self
                .outcome
                .as_ref()
                .and_then(|o| o.preview.as_ref())
                .map_or(0, String::len)
    }

    pub(super) fn publish(
        self,
        cx: &ConnectionTo<Client>,
        outbox: &Outbox,
        id: &str,
        shown: &mut resume::Shown,
        call: &mut v2::ToolCallUpdate,
        previous: Option<&str>,
    ) -> Result<(), Error> {
        let card = call.tool_call_id.to_string();
        let first = !shown.terminals.contains_key(&card);
        let notify = |update| {
            outbox.notify(
                cx,
                "session/update",
                encode_native(v2::UpdateSessionNotification::new(
                    id,
                    Update::TerminalUpdate(update),
                ))?,
            )
        };
        if first {
            let mut update = v2::TerminalUpdate::new(self.id.clone());
            if let Some(command) = self.command {
                update = update.command(command);
            }
            notify(update)?;
            shown.terminals.insert(
                card.clone(),
                resume::ShownTerminal {
                    id: self.id.clone(),
                    exited: false,
                },
            );
        }
        if first || !call.content.is_undefined() {
            if first
                && call.content.is_undefined()
                && let Some((_, existing)) = shown.card(&card)
            {
                call.content = existing.content.clone();
            }
            reference(call, &self.id);
        }
        if prompts::tools::terminal(call) {
            let outcome = self.outcome.unwrap_or_default();
            let last = previous.filter(|_| !first);
            if let Some(text) = outcome.preview
                && last != Some(&text)
            {
                let update = output(&self.id, last, &text, None);
                outbox.preview(
                    cx,
                    vec![encode_native(v2::UpdateSessionNotification::new(
                        id, update,
                    ))?],
                )?;
            }
            notify(v2::TerminalUpdate::new(self.id).exit_status(outcome.status))?;
            shown.terminals.remove(&card);
        }
        Ok(())
    }
}

//! Change Data Capture (CDC), transactional `LISTEN`/`NOTIFY`, triggers,
//! and sandboxed UDF execution contracts.
//!
//! Covers Milestone M11 issues #137 (CDC stream), #138 (pub-sub notifications),
//! #139 (trigger registry), and #140 (`SqlUdf` / `WasmUdfSandbox`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use scrudb_common::{DbError, Result};

use crate::batch::ScalarValue;

/// Type of row mutation captured by [`CdcEvent`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CdcOp {
    /// Row inserted.
    Insert,
    /// Row updated.
    Update,
    /// Row deleted.
    Delete,
}

/// A single Change Data Capture event tagged by LSN, table name, and JSON payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CdcEvent {
    /// Monotonic log sequence number of the change.
    pub lsn: u64,
    /// Name of the affected table (normalized to ASCII lowercase).
    pub table: String,
    /// Mutation operation kind.
    pub op: CdcOp,
    /// Serialized JSON payload describing the change.
    pub payload_json: String,
}

#[derive(Clone, Debug)]
struct ConsumerState {
    table_filter: Option<String>,
    offset_lsn: u64,
}

/// Append-only CDC event stream supporting table filtering and tracked consumer offsets.
#[derive(Clone, Debug, Default)]
pub struct CdcStream {
    events: Vec<CdcEvent>,
    next_lsn: u64,
    consumers: HashMap<String, ConsumerState>,
}

impl CdcStream {
    /// Creates an empty [`CdcStream`] starting at LSN `1`.
    pub fn new() -> Self {
        Self {
            events: Vec::new(),
            next_lsn: 1,
            consumers: HashMap::new(),
        }
    }

    /// Appends a new [`CdcEvent`] with an automatically assigned LSN.
    pub fn emit(
        &mut self,
        table: impl Into<String>,
        op: CdcOp,
        payload_json: impl Into<String>,
    ) -> u64 {
        let lsn = self.next_lsn;
        self.next_lsn += 1;
        self.events.push(CdcEvent {
            lsn,
            table: table.into().to_ascii_lowercase(),
            op,
            payload_json: payload_json.into(),
        });
        lsn
    }

    /// Appends a pre-constructed [`CdcEvent`] and advances `next_lsn` past its LSN.
    pub fn emit_event(&mut self, mut event: CdcEvent) {
        event.table = event.table.to_ascii_lowercase();
        if event.lsn >= self.next_lsn {
            self.next_lsn = event.lsn + 1;
        }
        self.events.push(event);
    }

    /// Returns up to `limit` events strictly after `after_lsn`, optionally filtered by `table`.
    pub fn poll(&self, table_filter: Option<&str>, after_lsn: u64, limit: usize) -> Vec<&CdcEvent> {
        let normalized = table_filter.map(str::to_ascii_lowercase);
        self.events
            .iter()
            .filter(|e| e.lsn > after_lsn)
            .filter(|e| normalized.as_deref().is_none_or(|t| e.table == t))
            .take(limit)
            .collect()
    }

    /// Registers a named consumer with an optional table filter and starting offset.
    pub fn register_consumer(
        &mut self,
        name: impl Into<String>,
        table_filter: Option<String>,
        start_offset_lsn: u64,
    ) {
        self.consumers.insert(
            name.into(),
            ConsumerState {
                table_filter: table_filter.map(|t| t.to_ascii_lowercase()),
                offset_lsn: start_offset_lsn,
            },
        );
    }

    /// Polls up to `limit` events for a registered consumer and advances its offset.
    pub fn poll_consumer(&mut self, name: &str, limit: usize) -> Result<Vec<CdcEvent>> {
        let state = self
            .consumers
            .get(name)
            .ok_or_else(|| DbError::config_error(format!("CDC consumer '{name}' not found")))?;
        let batch: Vec<CdcEvent> = self
            .events
            .iter()
            .filter(|e| e.lsn > state.offset_lsn)
            .filter(|e| state.table_filter.as_deref().is_none_or(|t| e.table == t))
            .take(limit)
            .cloned()
            .collect();
        if let Some(last) = batch.last() {
            self.consumers
                .get_mut(name)
                .expect("consumer exists")
                .offset_lsn = last.lsn;
        }
        Ok(batch)
    }

    /// Returns the last delivered LSN offset for the named consumer.
    pub fn consumer_offset(&self, name: &str) -> Option<u64> {
        self.consumers.get(name).map(|c| c.offset_lsn)
    }

    /// Returns the highest LSN emitted so far, or `0` if empty.
    pub fn latest_lsn(&self) -> u64 {
        self.events.last().map(|e| e.lsn).unwrap_or(0)
    }
}

/// Delivered `LISTEN`/`NOTIFY` message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Notification {
    /// Channel name.
    pub channel: String,
    /// Message payload.
    pub payload: String,
    /// Transaction ID that emitted the notification.
    pub txn_id: u64,
}

/// Transactional `LISTEN`/`NOTIFY` pub-sub broker.
///
/// Notifications are queued per transaction and only become visible to
/// subscribers after [`Self::commit_txn`]. Calling [`Self::rollback_txn`]
/// discards all queued notifications for that transaction.
#[derive(Clone, Debug, Default)]
pub struct NotifyBroker {
    listeners: HashMap<String, HashSet<String>>,
    pending_by_txn: HashMap<u64, Vec<Notification>>,
    inboxes: HashMap<String, VecDeque<Notification>>,
}

impl NotifyBroker {
    /// Creates an empty [`NotifyBroker`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Subscribes `subscriber_id` to `channel`.
    pub fn listen(&mut self, subscriber_id: impl Into<String>, channel: impl Into<String>) {
        self.listeners
            .entry(channel.into())
            .or_default()
            .insert(subscriber_id.into());
    }

    /// Unsubscribes `subscriber_id` from `channel`.
    pub fn unlisten(&mut self, subscriber_id: &str, channel: &str) {
        if let Some(subs) = self.listeners.get_mut(channel) {
            subs.remove(subscriber_id);
        }
    }

    /// Queues a notification emitted inside transaction `txn_id`.
    pub fn notify(&mut self, txn_id: u64, channel: impl Into<String>, payload: impl Into<String>) {
        self.pending_by_txn
            .entry(txn_id)
            .or_default()
            .push(Notification {
                channel: channel.into(),
                payload: payload.into(),
                txn_id,
            });
    }

    /// Commits `txn_id` and delivers all of its queued notifications to active subscribers.
    ///
    /// Returns the total number of deliveries enqueued across subscribers.
    pub fn commit_txn(&mut self, txn_id: u64) -> usize {
        let Some(notes) = self.pending_by_txn.remove(&txn_id) else {
            return 0;
        };
        let mut delivered = 0usize;
        for note in notes {
            if let Some(subs) = self.listeners.get(&note.channel) {
                for sub in subs {
                    self.inboxes
                        .entry(sub.clone())
                        .or_default()
                        .push_back(note.clone());
                    delivered += 1;
                }
            }
        }
        delivered
    }

    /// Rolls back `txn_id`, discarding all queued notifications for that transaction.
    ///
    /// Returns the number of discarded notifications.
    pub fn rollback_txn(&mut self, txn_id: u64) -> usize {
        self.pending_by_txn
            .remove(&txn_id)
            .map_or(0, |notes| notes.len())
    }

    /// Returns the number of uncommitted notifications currently queued for `txn_id`.
    pub fn pending_count(&self, txn_id: u64) -> usize {
        self.pending_by_txn.get(&txn_id).map_or(0, Vec::len)
    }

    /// Drains all committed notifications awaiting delivery to `subscriber_id`.
    pub fn drain_notifications(&mut self, subscriber_id: &str) -> Vec<Notification> {
        self.inboxes
            .get_mut(subscriber_id)
            .map(|q| q.drain(..).collect())
            .unwrap_or_default()
    }
}

/// Execution phase of a database trigger.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TriggerTiming {
    /// Fired before the mutation is applied.
    Before,
    /// Fired after the mutation is applied.
    After,
}

/// Mutation event that fires a trigger.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TriggerEvent {
    /// Trigger on `INSERT`.
    Insert,
    /// Trigger on `UPDATE`.
    Update,
    /// Trigger on `DELETE`.
    Delete,
}

/// Row context passed to a registered trigger handler.
#[derive(Clone, Debug)]
pub struct TriggerContext<'a> {
    /// Target table name.
    pub table: &'a str,
    /// Triggering mutation event.
    pub event: TriggerEvent,
    /// Previous row values (`UPDATE`/`DELETE`).
    pub old_row: Option<&'a [ScalarValue]>,
    /// New row values (`INSERT`/`UPDATE`).
    pub new_row: Option<&'a [ScalarValue]>,
}

/// Type-erased callback invoked when a trigger fires.
pub type TriggerFn = dyn Fn(&TriggerContext<'_>) -> Result<()> + Send + Sync;

/// Definition of a registered table trigger.
#[derive(Clone)]
pub struct TriggerDef {
    /// Unique trigger name.
    pub name: String,
    /// Target table name (case-insensitive).
    pub table: String,
    /// Timing phase (`BEFORE` / `AFTER`).
    pub timing: TriggerTiming,
    /// Event kind (`INSERT` / `UPDATE` / `DELETE`).
    pub event: TriggerEvent,
    /// Handler function invoked on match.
    pub handler: Arc<TriggerFn>,
}

/// Registry storing and dispatching table triggers.
#[derive(Clone, Default)]
pub struct TriggerRegistry {
    triggers: Vec<TriggerDef>,
}

impl TriggerRegistry {
    /// Creates an empty [`TriggerRegistry`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a new trigger, rejecting duplicate names.
    pub fn register(&mut self, mut def: TriggerDef) -> Result<()> {
        if self.triggers.iter().any(|t| t.name == def.name) {
            return Err(DbError::config_error(format!(
                "trigger '{}' already exists",
                def.name
            )));
        }
        def.table = def.table.to_ascii_lowercase();
        self.triggers.push(def);
        Ok(())
    }

    /// Drops a trigger by name, returning `true` if it existed.
    pub fn drop_trigger(&mut self, name: &str) -> bool {
        let before = self.triggers.len();
        self.triggers.retain(|t| t.name != name);
        self.triggers.len() != before
    }

    /// Fires all triggers matching `(table, timing, event)` in registration order.
    ///
    /// Returns the number of triggers invoked.
    pub fn fire(
        &self,
        table: &str,
        timing: TriggerTiming,
        event: TriggerEvent,
        old_row: Option<&[ScalarValue]>,
        new_row: Option<&[ScalarValue]>,
    ) -> Result<usize> {
        let normalized = table.to_ascii_lowercase();
        let ctx = TriggerContext {
            table: &normalized,
            event,
            old_row,
            new_row,
        };
        let mut fired = 0usize;
        for trig in &self.triggers {
            if trig.table == normalized && trig.timing == timing && trig.event == event {
                (trig.handler)(&ctx)?;
                fired += 1;
            }
        }
        Ok(fired)
    }

    /// Lists registered trigger names, optionally filtered by table.
    pub fn list_triggers(&self, table: Option<&str>) -> Vec<&str> {
        let normalized = table.map(str::to_ascii_lowercase);
        self.triggers
            .iter()
            .filter(|t| normalized.as_deref().is_none_or(|n| t.table == n))
            .map(|t| t.name.as_str())
            .collect()
    }
}

/// Type-erased callback implementing a scalar [`SqlUdf`].
pub type SqlUdfFn = dyn Fn(&[ScalarValue]) -> Result<ScalarValue> + Send + Sync;

/// Scalar user-defined function (UDF) signature callable from SQL execution.
#[derive(Clone)]
pub struct SqlUdf {
    /// Function name.
    pub name: String,
    /// Required argument arity.
    pub arg_count: usize,
    /// Function body.
    pub func: Arc<SqlUdfFn>,
}

impl SqlUdf {
    /// Creates a new [`SqlUdf`].
    pub fn new(
        name: impl Into<String>,
        arg_count: usize,
        func: impl Fn(&[ScalarValue]) -> Result<ScalarValue> + Send + Sync + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            arg_count,
            func: Arc::new(func),
        }
    }

    /// Invokes the UDF after verifying argument count.
    pub fn call(&self, args: &[ScalarValue]) -> Result<ScalarValue> {
        if args.len() != self.arg_count {
            return Err(DbError::invalid_input(format!(
                "UDF '{}' expects {} argument(s), got {}",
                self.name,
                self.arg_count,
                args.len()
            )));
        }
        (self.func)(args)
    }
}

/// Resource limits enforced by [`WasmUdfSandbox`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SandboxLimits {
    /// Maximum deterministic instruction fuel budget per invocation.
    pub max_fuel: u64,
    /// Maximum linear memory budget in bytes per invocation.
    pub max_memory_bytes: usize,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            max_fuel: 10_000,
            max_memory_bytes: 1024 * 1024,
        }
    }
}

/// Deterministic stack-machine instruction set modeled for the WASM UDF sandbox contract.
///
/// Zero IO and zero network capabilities are permitted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WasmOp {
    /// Pushes a 64-bit integer constant onto the operand stack.
    PushConst(i64),
    /// Loads integer argument `index` onto the operand stack.
    LoadArg(usize),
    /// Pops two integers and pushes their wrapping sum.
    Add,
    /// Pops two integers and pushes their wrapping difference.
    Sub,
    /// Pops two integers and pushes their wrapping product.
    Mul,
    /// Pops two integers and pushes their quotient (error on division by zero).
    Div,
    /// Reserves `bytes` from the sandbox linear memory budget.
    AllocBytes(usize),
    /// Attempts a forbidden host filesystem/IO operation (always rejected).
    HostIoAttempt(&'static str),
    /// Attempts a forbidden host network operation (always rejected).
    HostNetAttempt(&'static str),
    /// Halts execution and returns the top of stack.
    Return,
}

/// Sandboxed WASM UDF module definition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WasmUdfModule {
    /// Module name.
    pub name: String,
    /// Instruction sequence.
    pub instructions: Vec<WasmOp>,
    /// Static linear memory footprint required before execution.
    pub memory_required_bytes: usize,
}

/// Result returned from a successful [`WasmUdfSandbox::execute`] invocation.
#[derive(Clone, Debug, PartialEq)]
pub struct WasmExecResult {
    /// Computed scalar return value.
    pub value: ScalarValue,
    /// Deterministic fuel units consumed.
    pub fuel_used: u64,
    /// Peak linear memory bytes used during execution.
    pub peak_memory_bytes: usize,
}

/// Capability-free sandbox contract enforcing fuel and memory limits with zero IO/network.
#[derive(Clone, Copy, Debug, Default)]
pub struct WasmUdfSandbox {
    limits: SandboxLimits,
}

impl WasmUdfSandbox {
    /// Creates a new [`WasmUdfSandbox`] with the specified resource limits.
    pub fn new(limits: SandboxLimits) -> Self {
        Self { limits }
    }

    /// Returns the configured [`SandboxLimits`].
    pub fn limits(&self) -> SandboxLimits {
        self.limits
    }

    /// Executes `module` with `args` under strict fuel, memory, and zero-IO/network limits.
    pub fn execute(&self, module: &WasmUdfModule, args: &[ScalarValue]) -> Result<WasmExecResult> {
        if module.memory_required_bytes > self.limits.max_memory_bytes {
            return Err(DbError::out_of_memory(format!(
                "WASM UDF '{}' requires {} bytes, exceeding limit {}",
                module.name, module.memory_required_bytes, self.limits.max_memory_bytes
            )));
        }

        let mut stack: Vec<i64> = Vec::new();
        let mut fuel_used = 0u64;
        let mut memory_used = module.memory_required_bytes;

        for op in &module.instructions {
            fuel_used += 1;
            if fuel_used > self.limits.max_fuel {
                return Err(DbError::query_canceled(format!(
                    "WASM UDF '{}' exceeded fuel limit of {}",
                    module.name, self.limits.max_fuel
                )));
            }

            match op {
                WasmOp::PushConst(v) => stack.push(*v),
                WasmOp::LoadArg(idx) => {
                    let val = args
                        .get(*idx)
                        .and_then(ScalarValue::as_i64)
                        .ok_or_else(|| {
                            DbError::invalid_input(format!(
                                "WASM UDF '{}' missing integer argument {idx}",
                                module.name
                            ))
                        })?;
                    stack.push(val);
                }
                WasmOp::Add => {
                    let (a, b) = pop_pair(&mut stack, &module.name)?;
                    stack.push(a.wrapping_add(b));
                }
                WasmOp::Sub => {
                    let (a, b) = pop_pair(&mut stack, &module.name)?;
                    stack.push(a.wrapping_sub(b));
                }
                WasmOp::Mul => {
                    let (a, b) = pop_pair(&mut stack, &module.name)?;
                    stack.push(a.wrapping_mul(b));
                }
                WasmOp::Div => {
                    let (a, b) = pop_pair(&mut stack, &module.name)?;
                    if b == 0 {
                        return Err(DbError::invalid_input("division by zero in WASM UDF"));
                    }
                    stack.push(a.wrapping_div(b));
                }
                WasmOp::AllocBytes(bytes) => {
                    memory_used = memory_used.checked_add(*bytes).ok_or_else(|| {
                        DbError::out_of_memory("WASM UDF memory allocation overflow")
                    })?;
                    if memory_used > self.limits.max_memory_bytes {
                        return Err(DbError::out_of_memory(format!(
                            "WASM UDF '{}' exceeded memory limit of {} bytes",
                            module.name, self.limits.max_memory_bytes
                        )));
                    }
                }
                WasmOp::HostIoAttempt(target) => {
                    return Err(DbError::not_supported(format!(
                        "WASM UDF sandbox denies IO access to '{target}'"
                    )));
                }
                WasmOp::HostNetAttempt(target) => {
                    return Err(DbError::not_supported(format!(
                        "WASM UDF sandbox denies network access to '{target}'"
                    )));
                }
                WasmOp::Return => break,
            }
        }

        let value = stack
            .pop()
            .map(ScalarValue::Int64)
            .unwrap_or(ScalarValue::Null);
        Ok(WasmExecResult {
            value,
            fuel_used,
            peak_memory_bytes: memory_used,
        })
    }
}

fn pop_pair(stack: &mut Vec<i64>, module_name: &str) -> Result<(i64, i64)> {
    let b = stack
        .pop()
        .ok_or_else(|| DbError::invalid_input(format!("stack underflow in '{module_name}'")))?;
    let a = stack
        .pop()
        .ok_or_else(|| DbError::invalid_input(format!("stack underflow in '{module_name}'")))?;
    Ok((a, b))
}

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::rc::Rc;

use grapt_types::ToolDefinitionId;
use rquickjs::{Ctx, Function, Object, Persistent, Promise, String as JsString, Value};

use super::{
    bounded_json, read_frame, write_frame, ExecuteRequest, HostCall, HostFailure, HostReply,
    HostResult, ProtocolError, WorkerMessage, ARGUMENT_BYTES, HOST_CALLS, IN_FLIGHT,
    QUEUED_ARGUMENT_BYTES,
};

/// The host side of one guest. Its functions are held as persistent handles so
/// the engine can leave the context between rounds; drop it before the runtime.
pub(super) struct Bridge {
    queue: Rc<RefCell<VecDeque<HostCall>>>,
    outstanding: Rc<RefCell<BTreeMap<u16, ToolDefinitionId>>>,
    queued_bytes: Rc<Cell<usize>>,
    /// Built before any guest code runs and never reachable from it.
    functions: Persistent<Object<'static>>,
}

fn rejected() -> rquickjs::Error {
    rquickjs::Error::new_from_js_message(
        "request",
        "host call",
        "invalid or over-bound host request",
    )
}

impl Bridge {
    pub(super) fn new<'js>(ctx: &Ctx<'js>, request: &ExecuteRequest) -> rquickjs::Result<Self> {
        let queue = Rc::new(RefCell::new(VecDeque::new()));
        let outstanding = Rc::new(RefCell::new(BTreeMap::new()));
        let queued_bytes = Rc::new(Cell::new(0_usize));
        let count = Cell::new(0_usize);
        let pending = Rc::clone(&queue);
        let active = Rc::clone(&outstanding);
        let bytes = Rc::clone(&queued_bytes);
        let catalog = request.catalog.clone();
        let allowed: BTreeSet<_> = request.tools.iter().map(|tool| tool.name.clone()).collect();
        let send = Function::new(
            ctx.clone(),
            move |name: JsString<'js>, input: JsString<'js>| -> rquickjs::Result<u16> {
                let name = name.to_cstring()?.validate().map_err(|_| rejected())?;
                let input = input.to_cstring()?.validate().map_err(|_| rejected())?;
                if name.len() > 256
                    || input.len() > ARGUMENT_BYTES
                    || count.get() >= HOST_CALLS
                    || active.borrow().len() >= IN_FLIGHT
                    || bytes.get().saturating_add(input.len()) > QUEUED_ARGUMENT_BYTES
                {
                    return Err(rejected());
                }
                let tool = ToolDefinitionId::new(name.as_str()).ok_or_else(rejected)?;
                if !allowed.contains(&tool) {
                    return Err(rejected());
                }
                let arguments: serde_json::Value =
                    serde_json::from_str(input.as_str()).map_err(|_| rejected())?;
                if !arguments.is_object() {
                    return Err(rejected());
                }
                let ordinal = u16::try_from(count.get()).map_err(|_| rejected())?;
                count.set(count.get() + 1);
                bytes.set(bytes.get() + input.len());
                active.borrow_mut().insert(ordinal, tool.clone());
                pending.borrow_mut().push_back(HostCall {
                    ordinal,
                    catalog: catalog.clone(),
                    tool,
                    arguments,
                });
                Ok(ordinal)
            },
        )?;
        let create: Function = ctx.eval(
            "((send,names)=>{const pending=new Map(); const get=pending.get.bind(pending); \
             const set=pending.set.bind(pending); const remove=pending.delete.bind(pending); \
             const approvals=new WeakSet(); const mark=approvals.add.bind(approvals); \
             const isApprovalFailure=approvals.has.bind(approvals); \
             const failures=new WeakMap(); const markFailure=failures.set.bind(failures); \
             const isFailure=failures.has.bind(failures); const failureData=failures.get.bind(failures); const failureReason=e=>failureData(e)?.reason; const S=String; const ErrorCtor=Error; const TypeErrorCtor=TypeError; const isSyntaxError=Object.prototype.isPrototypeOf.bind(SyntaxError.prototype); const ReferenceErrorCtor=ReferenceError; const RangeErrorCtor=RangeError; \
             const own=Object.prototype.hasOwnProperty; const hasOwn=own.call.bind(own); const stringify=JSON.stringify; const PromiseCtor=Promise; const tools=Object.create(null); \
             for(const name of names) Object.defineProperty(tools,name,{enumerable:true,value(input){ \
               const ordinal=send(name,stringify(input)); \
               return new PromiseCtor((resolve,reject)=>set(ordinal,{resolve,reject})); \
             }}); return {tools:Object.freeze(tools),round:async()=>{await undefined},isSyntaxError,isApprovalFailure,failureReason,errorKind(e){if(e instanceof TypeErrorCtor)return 'type_error';if(e instanceof ReferenceErrorCtor)return 'reference_error';if(e instanceof RangeErrorCtor)return 'range_error';return 'guest_error';},settle(ordinal,ok,value){ \
               const entry=get(ordinal); if(!entry) throw new Error('unknown host reply'); \
               remove(ordinal); if(ok) entry.resolve(value); else { const message=hasOwn(value,'message')?value.message:undefined; markFailure(value,{reason:value.error,description:'tool '+S(value.tool)+' failed ('+S(value.error)+')'+(typeof message==='string'?': '+message:'')}); \
                 if(value.error==='approval_unavailable') mark(value); entry.reject(value); } \
             },describe(e){try{ \
               if(e!==null&&typeof e==='object'&&isFailure(e)) return failureData(e).description; \
               if(e instanceof ErrorCtor){const stack=typeof e.stack==='string'?e.stack:''; \
                 const at=stack.slice(0,stack.indexOf('\\n')<0?stack.length:stack.indexOf('\\n')).trim(); \
                 return S(e.name)+': '+S(e.message)+(at?' '+at:'');} \
               if(typeof e==='string') return e; const text=stringify(e); \
               return text===undefined?S(e):text; \
             }catch(_){return 'the thrown value could not be described';}}};})"
        )?;
        let names: Vec<_> = request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        let names = bounded_json(&names, super::CATALOG_BYTES).map_err(|_| rejected())?;
        let names: Value = ctx.json_parse(names)?;
        let created: Object = create.call((send, names))?;
        ctx.globals()
            .set("tools", created.get::<_, Object>("tools")?)?;
        // Full schemas stay inside the existing bounded guest catalog until
        // the model explicitly returns one as an ordinary tool result.
        let catalog = bounded_json(&request.tools, super::CATALOG_BYTES).map_err(|_| rejected())?;
        let catalog: Value = ctx.json_parse(catalog)?;
        let describe: Function = ctx.eval(include_str!("catalog.js"))?;
        let catalog: Object = describe.call((catalog,))?;
        ctx.globals().set("catalog", catalog)?;
        Ok(Self {
            queue,
            outstanding,
            queued_bytes,
            functions: Persistent::save(ctx, created),
        })
    }

    fn function<'js>(&self, ctx: &Ctx<'js>, name: &str) -> rquickjs::Result<Function<'js>> {
        self.functions.clone().restore(ctx)?.get(name)
    }

    /// Run the jobs queued so far, and no job they queue in turn. The marker
    /// joins the back of the queue and its promise settles when it runs, so an
    /// endless chain of jobs returns control after every link. Its `await`
    /// uses engine internals that guest code cannot replace. A failing job ends
    /// its round at once and its error is returned.
    pub(super) fn run_round<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Option<Value<'js>>> {
        let marker: Promise = self.function(ctx, "round")?.call(())?;
        Ok(marker.finish::<()>().is_err().then(|| ctx.catch()))
    }

    /// Why a program could not start: its syntax, or a bound it met at once.
    pub(super) fn start_failure(&self, value: Value<'_>) -> super::GuestFailure {
        let syntax = self
            .function(&value.ctx().clone(), "isSyntaxError")
            .and_then(|check| check.call::<_, bool>((value,)))
            .unwrap_or(true);
        if syntax {
            super::GuestFailure::InvalidSource
        } else {
            super::GuestFailure::GuestError
        }
    }

    pub(super) fn approval_failure(&self, value: Value<'_>) -> bool {
        self.function(&value.ctx().clone(), "isApprovalFailure")
            .and_then(|check| check.call::<_, bool>((value,)))
            .unwrap_or(false)
    }

    pub(super) fn error_kind(&self, value: Value<'_>) -> super::GuestFailure {
        let kind = self
            .function(&value.ctx().clone(), "errorKind")
            .and_then(|kind| kind.call::<_, String>((value,)))
            .ok();
        match kind.as_deref() {
            Some("type_error") => super::GuestFailure::TypeError,
            Some("reference_error") => super::GuestFailure::ReferenceError,
            Some("range_error") => super::GuestFailure::RangeError,
            _ => super::GuestFailure::GuestError,
        }
    }

    pub(super) fn nested_failure(&self, value: Value<'_>) -> Option<HostFailure> {
        let reason = self
            .function(&value.ctx().clone(), "failureReason")
            .and_then(|reason| reason.call::<_, Option<String>>((value,)))
            .ok()??;
        serde_json::from_value(serde_json::Value::String(reason)).ok()
    }

    /// What a thrown value says, bounded: an Error's name, message and first
    /// stack frame; a nested refusal's tool, reason and text; else the value.
    pub(super) fn describe(&self, value: Value<'_>) -> Option<String> {
        let text = self
            .function(&value.ctx().clone(), "describe")
            .and_then(|describe| describe.call::<_, String>((value,)))
            .ok()?;
        super::bounded_detail(&text)
    }

    pub(super) fn exchange<R: Read, W: Write>(
        &self,
        ctx: &Ctx<'_>,
        reader: &mut R,
        writer: &mut W,
    ) -> Result<bool, ProtocolError> {
        while let Some(call) = self.queue.borrow_mut().pop_front() {
            write_frame(writer, &WorkerMessage::Call { call })?;
        }
        self.queued_bytes.set(0);
        if self.outstanding.borrow().is_empty() {
            return Ok(false);
        }
        let reply: HostReply = read_frame(reader)?;
        let Some(tool) = self.outstanding.borrow_mut().remove(&reply.ordinal) else {
            return Err(ProtocolError::Invalid("host reply identity"));
        };
        let (ok, value) = match reply.result {
            HostResult::Completed { value } => (true, value),
            HostResult::Failed { reason, message } => {
                let mut error = serde_json::json!({"error":reason,"tool":tool.as_str()});
                if reason == super::HostFailure::ApprovalUnavailable {
                    error["message"] = "approval unavailable (headless): no matching approver is attached; no effect ran".into();
                } else if let Some(message) = message.as_deref().and_then(super::bounded_detail) {
                    error["message"] = message.into();
                }
                (false, error)
            }
        };
        let value = bounded_json(&value, ARGUMENT_BYTES)?;
        let value: Value = ctx
            .json_parse(value)
            .map_err(|_| ProtocolError::Invalid("host reply value"))?;
        self.function(ctx, "settle")
            .and_then(|settle| settle.call::<_, ()>((reply.ordinal, ok, value)))
            .map_err(|_| ProtocolError::Invalid("host reply settlement"))?;
        Ok(true)
    }
}

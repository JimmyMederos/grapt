use std::cell::Cell;
use std::io::{Read, Write};
use std::rc::Rc;

use rquickjs::{CString, Context, Ctx, Module, Persistent, Promise, Runtime, Value};

use super::{
    bridge::Bridge, read_frame, write_frame, ExecuteRequest, GuestFailure, GuestResult,
    ProtocolError, WorkerMessage, HEAP_BYTES, INTERRUPT_VISITS, JOBS, OUTPUT_BYTES, STACK_BYTES,
};

/// One fresh guest on private pipes. EOF or malformed host frames cannot retry
/// a call. The parent owns elapsed timeout, cancellation, effects and quarantine.
pub fn run_worker<R: Read, W: Write>(reader: &mut R, writer: &mut W) -> Result<(), ProtocolError> {
    let request: ExecuteRequest = read_frame(reader)?;
    request.validate()?;
    let result = execute(&request, reader, writer)?;
    write_frame(writer, &WorkerMessage::Finished { result })
}

fn runtime() -> Result<Runtime, ProtocolError> {
    let runtime = Runtime::new().map_err(|_| ProtocolError::Invalid("guest initialization"))?;
    runtime.set_memory_limit(HEAP_BYTES);
    runtime.set_max_stack_size(STACK_BYTES);
    Ok(runtime)
}

fn program(source: &str) -> Result<String, ProtocolError> {
    // Module::declare registers its module. Discard this entire runtime before
    // execution so dynamic import cannot execute the parsing probe a second time.
    let parser = runtime()?;
    let context = Context::full(&parser).map_err(|_| ProtocolError::Invalid("parser context"))?;
    let module = context.with(|ctx| {
        let valid = Module::declare(ctx.clone(), "codemode-parse", source).is_ok();
        if !valid {
            let _exception = ctx.catch();
        }
        valid
    });
    Ok(if module {
        source.to_owned()
    } else {
        format!("await (async function(){{\n{source}\n}})()")
    })
}

fn failed(reason: GuestFailure) -> GuestResult {
    GuestResult::Failed {
        reason,
        detail: None,
        nested_failure: None,
    }
}

fn execute<R: Read, W: Write>(
    request: &ExecuteRequest,
    reader: &mut R,
    writer: &mut W,
) -> Result<GuestResult, ProtocolError> {
    let program = program(&request.code)?;
    let runtime = runtime()?;
    let visits = Rc::new(Cell::new(0_usize));
    let count = Rc::clone(&visits);
    runtime.set_interrupt_handler(Some(Box::new(move || {
        let next = count.get().saturating_add(1);
        count.set(next);
        next >= INTERRUPT_VISITS
    })));
    let context = Context::full(&runtime).map_err(|_| ProtocolError::Invalid("guest context"))?;
    // Persistent handles must drop before the runtime, so they come after it.
    let started = context.with(|ctx| -> Result<_, ProtocolError> {
        let bridge =
            Bridge::new(&ctx, request).map_err(|_| ProtocolError::Invalid("guest bridge"))?;
        Ok(match ctx.eval_promise(program) {
            Ok(promise) => Ok((bridge, Persistent::save(&ctx, promise))),
            Err(_) => {
                let error = ctx.catch();
                Err(GuestResult::Failed {
                    reason: bridge.start_failure(error.clone()),
                    detail: bridge.describe(error),
                    nested_failure: None,
                })
            }
        })
    })?;
    let result = match &started {
        Ok((bridge, promise)) => run(&context, &runtime, &visits, bridge, promise, reader, writer)?,
        Err(refused) => refused.clone(),
    };
    Ok(if visits.get() >= INTERRUPT_VISITS {
        failed(GuestFailure::Interrupted)
    } else {
        result
    })
}

/// Alternate rounds of queued jobs with host exchanges until the program
/// settles or meets a bound.
fn run<R: Read, W: Write>(
    context: &Context,
    runtime: &Runtime,
    visits: &Cell<usize>,
    bridge: &Bridge,
    promise: &Persistent<Promise<'static>>,
    reader: &mut R,
    writer: &mut W,
) -> Result<GuestResult, ProtocolError> {
    for rounds in 0..=JOBS {
        if let Some(result) = context.with(|ctx| settled(&ctx, bridge, promise))? {
            return Ok(result);
        }
        if rounds == JOBS {
            break;
        }
        // An interrupted guest gets neither another round nor a host wait.
        if visits.get() >= INTERRUPT_VISITS {
            return Ok(failed(GuestFailure::Interrupted));
        }
        if runtime.is_job_pending() {
            // A job fails when memory or time runs out, or on an exception
            // nothing caught. The guest is over: no further call reaches the host.
            let ended = context.with(|ctx| {
                let error = match bridge.run_round(&ctx) {
                    Ok(None) => return Ok(None),
                    Ok(Some(error)) => error,
                    Err(_) => ctx.catch(),
                };
                let result = settled(&ctx, bridge, promise)?;
                Ok::<_, ProtocolError>(Some(result.unwrap_or_else(|| guest_error(bridge, error))))
            })?;
            if let Some(result) = ended {
                return Ok(result);
            }
        } else if !context.with(|ctx| bridge.exchange(&ctx, reader, writer))? {
            return Ok(failed(GuestFailure::UnresolvedPromise));
        }
    }
    Ok(failed(GuestFailure::JobLimit))
}

fn guest_error(bridge: &Bridge, error: Value<'_>) -> GuestResult {
    GuestResult::Failed {
        reason: GuestFailure::GuestError,
        detail: bridge.describe(error),
        nested_failure: None,
    }
}

/// The guest's result once its program has settled.
fn settled(
    ctx: &Ctx<'_>,
    bridge: &Bridge,
    promise: &Persistent<Promise<'static>>,
) -> Result<Option<GuestResult>, ProtocolError> {
    let promise = promise
        .clone()
        .restore(ctx)
        .map_err(|_| ProtocolError::Invalid("guest promise"))?;
    let Some(result) = promise.result::<Value>() else {
        return Ok(None);
    };
    let value = match result {
        Ok(value) => value,
        Err(_) => {
            let error = ctx.catch();
            return Ok(Some(if bridge.approval_failure(error.clone()) {
                failed(GuestFailure::ApprovalUnavailable)
            } else {
                let nested_failure = bridge.nested_failure(error.clone());
                GuestResult::Failed {
                    reason: if nested_failure.is_some() {
                        GuestFailure::GuestError
                    } else {
                        bridge.error_kind(error.clone())
                    },
                    nested_failure,
                    detail: bridge.describe(error),
                }
            }));
        }
    };
    let Ok(text) = ctx.json_stringify(value) else {
        return Ok(Some(failed(GuestFailure::SerializationError)));
    };
    let Some(text) = text else {
        return Ok(Some(GuestResult::Completed { value: None }));
    };
    let Ok(text) = text.to_cstring().and_then(CString::validate) else {
        return Ok(Some(failed(GuestFailure::SerializationError)));
    };
    if text.len() > OUTPUT_BYTES {
        return Ok(Some(failed(GuestFailure::OutputLimit)));
    }
    // eval_promise returns a wrapper whose optional value distinguishes
    // JavaScript undefined from JSON null.
    let value: serde_json::Value = serde_json::from_str(text.as_str())?;
    Ok(Some(GuestResult::Completed {
        value: value.get("value").cloned(),
    }))
}

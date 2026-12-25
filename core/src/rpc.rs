use crate::problem::{ErrorKind, Problem};
use crate::stop_signals::cancel_on_signal;
use crate::{execution, management};
use serde_json::{Value, json};
use std::{collections::HashMap, io};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
pub const VERSION: u64 = 1;
/// JSON Schema of the requests and responses. `core/protocol` links to the document in `docs/protocol`, which keeps
/// this package complete without the rest of the repository.
pub const SCHEMA: &str = include_str!("../protocol/v1.schema.json");
pub const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;

pub async fn record<R: AsyncBufRead + Unpin>(
    input: &mut R,
    limit: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut record = Vec::new();
    loop {
        let buffer = input.fill_buf().await?;
        if buffer.is_empty() {
            return if record.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unterminated JSONL record",
                ))
            };
        }
        let end = buffer.iter().position(|b| *b == b'\n');
        let count = end.map_or(buffer.len(), |n| n + 1);
        if record.len() + count > limit + 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "JSONL record limit exceeded",
            ));
        }
        record.extend_from_slice(&buffer[..count]);
        input.consume(count);
        if end.is_some() {
            record.pop();
            if record.last() == Some(&b'\r') {
                record.pop();
            }
            return Ok(Some(record));
        }
    }
}

fn enqueue_response(
    tasks: &mut JoinSet<()>,
    output: &mpsc::Sender<Value>,
    stop: &CancellationToken,
    response: Value,
) {
    let output = output.clone();
    let stop = stop.clone();
    tasks.spawn(async move {
        tokio::select! { _ = stop.cancelled()=>{}, _ = output.send(response)=>{} }
    });
}

/// Answers a request that violates the protocol. Its kind belongs to envelopes and never appears in a result.
fn refusal(id: Value, message: impl Into<String>) -> Value {
    json!({"version":VERSION,"id":id,"error":{"kind":"protocol","message":message.into()}})
}

/// Answers a valid request that could not be fulfilled.
fn failure(id: Value, problem: Problem) -> Value {
    json!({"version":VERSION,"id":id,"error":Value::from(problem)})
}

pub async fn serve() -> Result<(), String> {
    let stop = CancellationToken::new();
    let _signals = cancel_on_signal(&stop)?;
    let writer_stop = stop.clone();
    let (output_tx, mut output_rx) = mpsc::channel::<Value>(4);
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(value) = output_rx.recv().await {
            let mut bytes = serde_json::to_vec(&value).map_err(|e| e.to_string())?;
            bytes.push(b'\n');
            if let Err(error) = stdout.write_all(&bytes).await {
                writer_stop.cancel();
                return Err(error.to_string());
            }
            if let Err(error) = stdout.flush().await {
                writer_stop.cancel();
                return Err(error.to_string());
            }
        }
        Ok::<(), String>(())
    });
    let mut input = BufReader::new(tokio::io::stdin());
    let mut runs = HashMap::<String, CancellationToken>::new();
    let mut tasks = JoinSet::new();
    loop {
        // Keep reading EOF/cancellation even when a client stops draining control replies.
        if tasks.len() >= 128 {
            stop.cancel();
            break;
        }
        let bytes = tokio::select! {_ = stop.cancelled()=>break,bytes=record(&mut input,MAX_REQUEST_BYTES)=>bytes};
        let bytes = match bytes {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err(e) => {
                enqueue_response(
                    &mut tasks,
                    &output_tx,
                    &stop,
                    refusal(Value::Null, e.to_string()),
                );
                break;
            }
        };
        if bytes.is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(e) => {
                enqueue_response(
                    &mut tasks,
                    &output_tx,
                    &stop,
                    refusal(Value::Null, format!("invalid JSON: {e}")),
                );
                continue;
            }
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        if request["version"].as_u64() != Some(VERSION)
            || (!id.is_string() && !id.is_i64() && !id.is_u64())
        {
            enqueue_response(
                &mut tasks,
                &output_tx,
                &stop,
                refusal(id, "expected version 1 and a string/integer id"),
            );
            continue;
        }
        let method = request["method"].as_str().unwrap_or("").to_owned();
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        if method.is_empty()
            || !params.is_object()
            || (method == "run" && params.get("stream").is_some_and(|v| !v.is_boolean()))
        {
            enqueue_response(
                &mut tasks,
                &output_tx,
                &stop,
                refusal(
                    id,
                    "method must be nonempty, params an object, and stream a boolean",
                ),
            );
            continue;
        }
        if method == "cancel" {
            let target = params["runId"].to_string();
            let cancelled = runs.get(&target).is_some_and(|token| {
                token.cancel();
                true
            });
            enqueue_response(
                &mut tasks,
                &output_tx,
                &stop,
                json!({"version":VERSION,"id":id,"result":{"cancelled":cancelled}}),
            );
            continue;
        }
        if method == "run" {
            let key = id.to_string();
            if runs.contains_key(&key) {
                enqueue_response(
                    &mut tasks,
                    &output_tx,
                    &stop,
                    refusal(id, "duplicate run id"),
                );
                continue;
            }
            if runs.len() >= 128 {
                enqueue_response(
                    &mut tasks,
                    &output_tx,
                    &stop,
                    refusal(id, "maximum runs per connection exceeded"),
                );
                continue;
            }
            let cancel = stop.child_token();
            runs.insert(key, cancel.clone());
            let tx = output_tx.clone();
            let transport_stop = stop.clone();
            tasks.spawn(async move {
                if params.get("stream").is_none_or(|v|v==true) {
                    let (event_tx,mut event_rx)=mpsc::channel(4);let runner=tokio::spawn(execution::execute(params["spec"].clone(),Some(event_tx),cancel));
                    loop {let event=tokio::select!{_ = transport_stop.cancelled()=>break,event=event_rx.recv()=>event};let Some(event)=event else{break;};tokio::select!{_ = transport_stop.cancelled()=>break,result=tx.send(json!({"version":VERSION,"id":id,"event":event}))=>{if result.is_err(){break;}}}}
                    drop(event_rx);
                    if let Err(error)=runner.await{tokio::select!{_ = transport_stop.cancelled()=>{},_ = tx.send(failure(id, Problem::new(ErrorKind::Agent, format!("run task failed: {error}"))))=>{}}}
                } else {let result=execution::execute(params["spec"].clone(),None,cancel).await;tokio::select!{_ = transport_stop.cancelled()=>{},_ = tx.send(json!({"version":VERSION,"id":id,"event":{"type":"done","result":result}}))=>{}}}
            });
        } else {
            let tx = output_tx.clone();
            let transport_stop = stop.clone();
            tasks.spawn(async move {
                let response = match management::dispatch(&method, &params).await {
                    Ok(value) => json!({"version":VERSION,"id":id,"result":value}),
                    Err(message) => failure(id, Problem::new(ErrorKind::InvalidSpec, message)),
                };
                tokio::select! {_ = transport_stop.cancelled()=>{},_ = tx.send(response)=>{}}
            });
        }
        // Completed ids stay reserved for the connection to prevent accidental cancellation of a reused id.
        while tasks.try_join_next().is_some() {}
    }
    stop.cancel();
    let drain = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(std::time::Duration::from_secs(120), drain)
        .await
        .is_err()
    {
        tasks.abort_all();
    }
    drop(output_tx);
    match tokio::time::timeout(std::time::Duration::from_secs(2), writer).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("protocol output did not drain".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn framing_is_bounded_and_requires_newlines() {
        let mut input = BufReader::new(&b"{\"ok\":true}\r\n"[..]);
        assert_eq!(
            record(&mut input, 32).await.unwrap().unwrap(),
            b"{\"ok\":true}"
        );
        let mut input = BufReader::new(&b"toolong\n"[..]);
        assert!(record(&mut input, 3).await.is_err());
        let mut input = BufReader::new(&b"{}"[..]);
        assert!(record(&mut input, 32).await.is_err());
    }
}

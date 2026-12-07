//! A topology agent that answers invocations without a model.
//!
//! Every other backend is a real assistant, so nothing could exercise a run end
//! to end without spending model calls — which is exactly the path most worth
//! testing. This stands in for one: it reads `OMAR INVOCATION` messages from
//! its side-channel queue, writes a type-correct value to each allowed effect, and completes.
//!
//! Only the thinking is faked. The compiler, VM, scheduler, superdense-time
//! barrier, invocation server and diagram stream all run for real.
//!
//! A prompt with `stub-ignore: N` in it plays a stalled agent: the first N
//! deliveries of each such invocation go unanswered, counted in the run's
//! temp directory so a restarted worker carries on the count.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::manager::{McpLaunchContext, TopologyMcpContext};

/// Marker the runtime puts on every delivered invocation.
const INVOCATION: &str = "OMAR INVOCATION";

pub fn run(context_file: &Path) -> Result<()> {
    let raw = std::fs::read_to_string(context_file)
        .with_context(|| format!("failed to read {}", context_file.display()))?;
    let context: McpLaunchContext = serde_json::from_str(&raw).context("invalid MCP context")?;
    let topology = context
        .topology
        .as_ref()
        .context("stub agent requires a topology context")?;

    let spool =
        std::env::var_os("OMAR_EVENT_SPOOL").context("stub agent requires OMAR_EVENT_SPOOL")?;
    // A worker of a `per` lifetime opens the conversation its attempt names,
    // and says so beside its spool for the runtime to check. The pid is what
    // ties the report to this worker, not an earlier one.
    let conversation = topology
        .scoped_attempt()
        .map(|attempt| &attempt.native_session);
    if let Some(conversation) = conversation {
        let file = crate::backend::stub::conversation_file(Path::new(&spool));
        let record = json!({"pid": std::process::id(), "session_id": conversation});
        if !crate::backend::spool::write_json_atomically(&file, &record) {
            bail!("could not record the conversation in {}", file.display());
        }
    }

    // Backends announce themselves; do the same so pane-readiness checks and a
    // human watching both see something sensible.
    match conversation {
        Some(conversation) => println!(
            "OMAR stub agent ready: {}/{} conversation {conversation}",
            topology.team, topology.agent
        ),
        None => println!(
            "OMAR stub agent ready: {}/{}",
            topology.team, topology.agent
        ),
    }
    std::io::stdout().flush().ok();

    let mut pending = None;
    let mut stops = std::env::var("OMAR_STUB_STOP_TURNS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    let mut usage_wait = std::env::var("OMAR_STUB_USAGE_WAIT_MILLIS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok());
    loop {
        for delivery in crate::backend::spool::drain_spool(Path::new(&spool)) {
            if !delivery.starts_with("OMAR REMINDER") && !delivery.starts_with("OMAR CONTINUE") {
                let Some((_, body)) = delivery.split_once(INVOCATION) else {
                    continue;
                };
                let fields = body
                    .lines()
                    .skip(1)
                    .take_while(|line| !line.trim().is_empty())
                    .filter_map(|line| line.split_once(':'))
                    .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
                    .collect::<BTreeMap<_, _>>();
                pending = Some((delivery, fields));
            }
            let Some((message, fields)) = &pending else {
                continue;
            };
            crate::supervision::backend_hook_response(
                &context,
                &json!({"hook_event_name":"Busy"}),
                "stub",
            )?;
            if let Some(millis) = usage_wait.take() {
                crate::supervision::backend_hook_response(
                    &context,
                    &json!({
                        "hook_event_name":"UsageLimit", "error":{"type":"usage_limit_reached", "resets_at":chrono::Utc::now().timestamp() + millis.div_ceil(1000) as i64}
                    }),
                    "stub",
                )?;
                continue;
            }
            if stops > 0 {
                stops -= 1;
            } else if stalls(message, fields) {
                println!(
                    "stub agent ignored {}",
                    fields.get("task_id").map_or("?", String::as_str)
                );
            } else {
                if let Ok(delay) = std::env::var("OMAR_STUB_WORK_MILLIS") {
                    std::thread::sleep(Duration::from_millis(delay.parse()?));
                }
                if let Some(seconds) = prompt_number(message, "stub-quiet:") {
                    std::thread::sleep(Duration::from_secs(seconds.into()));
                }
                for elapsed in 0..prompt_number(message, "stub-busy:").unwrap_or(0) {
                    println!("stub agent working ({elapsed}s)");
                    std::thread::sleep(Duration::from_millis(500));
                    println!("stub agent working ({elapsed}.5s)");
                    std::thread::sleep(Duration::from_millis(500));
                }
                if let Err(error) = answer(topology, fields) {
                    eprintln!("stub agent could not answer: {error:#}");
                }
                pending = None;
            }
            crate::supervision::backend_hook_response(
                &context,
                &json!({"hook_event_name":"Stop"}),
                "stub",
            )?;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn prompt_number(message: &str, marker: &str) -> Option<u32> {
    message
        .split_once(marker)?
        .1
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Whether to leave this delivery unanswered, as `stub-ignore: N` asks.
fn stalls(message: &str, fields: &BTreeMap<String, String>) -> bool {
    let Some(ignore) = prompt_number(message, "stub-ignore:") else {
        return false;
    };
    let (Some(temp), Some(task)) = (std::env::var_os("OMAR_TEMP"), fields.get("task_id")) else {
        return false;
    };
    let counter = Path::new(&temp).join(format!("stub-deliveries-{task}"));
    let seen = std::fs::read_to_string(&counter)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let _ = std::fs::write(&counter, (seen + 1).to_string());
    seen < ignore
}

fn answer(topology: &TopologyMcpContext, fields: &BTreeMap<String, String>) -> Result<()> {
    let task_id = fields
        .get("task_id")
        .context("invocation had no task_id")?
        .parse::<u64>()?;
    // `effects` is a JSON object of port name to declared type, which is all a
    // stub needs to produce something the runtime will accept.
    for (port, ty) in effect_types(fields)? {
        send(
            topology,
            json!({
                "op": "set_port",
                "task_id": task_id,
                "port": port,
                "value": stub_value(&ty),
            }),
        )?;
    }
    // A refused completion (a failing check) is a cue to keep working: the
    // writes stand, so completing again is the whole fix a stub can make.
    let mut refused = 0;
    while let Err(error) = send(topology, json!({"op": "complete", "task_id": task_id})) {
        refused += 1;
        if refused >= 5 || !error.to_string().contains("completion refused") {
            return Err(error);
        }
        println!("stub agent was refused on {task_id}, trying again");
    }
    println!("stub agent answered {task_id}");
    std::io::stdout().flush().ok();
    Ok(())
}

/// The type the runtime checks each effect against.
///
/// `effects` is a JSON object of port name to type, which is all a stub needs
/// to produce something the runtime will accept. An effect is spelled with the
/// program's type names, and `types` maps each name back to its definition.
fn effect_types(fields: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
    let effects: BTreeMap<String, String> = match fields.get("effects") {
        Some(raw) => serde_json::from_str(raw).context("invalid effects")?,
        None => BTreeMap::new(),
    };
    let types: BTreeMap<String, crate::topology::TypeState> = match fields.get("types") {
        Some(raw) => serde_json::from_str(raw).context("invalid types")?,
        None => BTreeMap::new(),
    };
    let definitions: BTreeMap<String, String> = types
        .into_iter()
        .map(|(name, declared)| (name, declared.ty))
        .collect();
    Ok(effects
        .into_iter()
        .map(|(port, ty)| {
            let ty = crate::topology::rename_type(&ty, &definitions);
            (port, ty)
        })
        .collect())
}

/// The simplest value the runtime's validator accepts for a declared type.
fn stub_value(ty: &str) -> Value {
    // A refined string admits only what it lists, so "stub" may be illegal.
    // verify rejects an empty refinement before the stub is launched.
    if let Some(allowed) = crate::topology::string_enum(ty) {
        return allowed.first().map(|o| json!(o)).unwrap_or(Value::Null);
    }
    if let Some(inner) = ty.strip_prefix("list<").and_then(|t| t.strip_suffix('>')) {
        return json!([stub_value(inner)]);
    }
    if ty.starts_with("option<") {
        return Value::Null;
    }
    match ty {
        "signal" => Value::Null,
        "bool" => json!(true),
        "int" => json!(0),
        "float" => json!(0.0),
        _ => json!("stub"),
    }
}

fn send(topology: &TopologyMcpContext, command: Value) -> Result<()> {
    let mut stream = TcpStream::connect(&topology.endpoint)
        .with_context(|| format!("topology runtime '{}' is unavailable", topology.endpoint))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    // The attempt key identifies the worker whose writes the runtime accepts.
    let request = json!({
        "token": topology.token,
        "team": topology.team,
        "agent": topology.agent,
        "attempt": topology.attempt.as_ref().map(|attempt| &attempt.key),
        "command": command,
    });
    serde_json::to_writer(&mut stream, &request)?;
    writeln!(stream)?;
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response)?;
    let parsed: Value = serde_json::from_str(&response).context("invalid runtime response")?;
    if let Some(error) = parsed.get("error").and_then(Value::as_str) {
        bail!("runtime rejected the write: {error}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_values_satisfy_every_declared_type() {
        // The runtime validates writes, so a stub that guesses wrong fails the
        // run rather than the test. Keep these in step with `validate_value`.
        for (ty, check) in [
            ("string", Value::is_string as fn(&Value) -> bool),
            ("path", Value::is_string),
            ("bytes", Value::is_string),
            ("bool", Value::is_boolean),
            ("signal", Value::is_null),
            ("option<int>", Value::is_null),
        ] {
            assert!(check(&stub_value(ty)), "{ty} produced {}", stub_value(ty));
        }
        assert_eq!(stub_value("int").as_i64(), Some(0));
        assert_eq!(stub_value("float").as_f64(), Some(0.0));
        let list = stub_value("list<int>");
        assert_eq!(list.as_array().map(|items| items.len()), Some(1));
        assert_eq!(list[0].as_i64(), Some(0));
    }

    #[test]
    fn a_refined_string_stubs_to_a_value_it_admits() {
        // "stub" is not one of these, so without the refinement branch every
        // program declaring one would fail its first write.
        assert_eq!(
            stub_value("string in [\"continue\",\"stop\"]"),
            json!("continue")
        );
        let list = stub_value("list<string in [\"a\",\"b\"]>");
        assert_eq!(list, json!(["a"]));
    }

    #[test]
    fn an_effect_named_by_type_resolves_to_what_the_runtime_checks() {
        // The runtime spells an effect `Decision`, and the stub must still
        // write a value the refinement admits.
        let fields = BTreeMap::from([
            (
                "effects".to_string(),
                r#"{"review.out":"Decision","review.all":"list<Decision>","review.note":"string"}"#
                    .to_string(),
            ),
            (
                "types".to_string(),
                r#"{"Decision":{"type":"string in [\"continue\",\"stop\"]","description":"d"}}"#
                    .to_string(),
            ),
        ]);
        let types = effect_types(&fields).unwrap();
        assert_eq!(types["review.out"], r#"string in ["continue","stop"]"#);
        assert_eq!(
            types["review.all"],
            r#"list<string in ["continue","stop"]>"#
        );
        assert_eq!(types["review.note"], "string");
        assert_eq!(stub_value(&types["review.out"]), json!("continue"));
        assert_eq!(stub_value(&types["review.all"]), json!(["continue"]));

        // A message with no named types is what it always was.
        let plain = BTreeMap::from([("effects".to_string(), r#"{"memo":"string"}"#.to_string())]);
        assert_eq!(effect_types(&plain).unwrap()["memo"], "string");
    }
}

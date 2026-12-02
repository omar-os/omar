use super::*;

#[derive(Serialize, Deserialize)]
struct Starter {
    id: String,
    title: String,
    category: String,
    description: String,
    prompt: String,
}

fn load() -> Result<Vec<Starter>> {
    Ok(serde_json::from_str(include_str!(
        "../../../templates/starters.json"
    ))?)
}

pub(crate) fn starters() -> (u16, Value) {
    respond(load().map(|starters| json!({ "starters": starters })))
}

pub(crate) fn use_starter(
    workspaces: &Arc<Workspaces>,
    origin: &Context_,
    body: &[u8],
) -> (u16, Value) {
    respond((|| {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Request {
            starter_id: String,
            request_id: String,
        }
        let request: Request = serde_json::from_slice(body)?;
        anyhow::ensure!(
            Uuid::parse_str(&request.request_id)?.to_string() == request.request_id,
            "invalid conversation ID"
        );
        let starter = load()?
            .into_iter()
            .find(|entry| entry.id == request.starter_id)
            .context("Unknown template. Reopen Browse templates.")?;
        let _selection = workspaces.selection.lock().expect("selection poisoned");
        // Configure the new chat before it is selected or its assistant starts.
        let backend_command = origin.command.lock().expect("command poisoned").clone();
        workspaces
            .history
            .lock()
            .expect("history poisoned")
            .reserve_template(&request.request_id, &starter.title, Some(&starter.id))?;
        let target = workspaces.get(&request.request_id)?;
        let _operation = target
            .chat_operation
            .lock()
            .expect("chat operation poisoned");
        let conversation = workspaces
            .history
            .lock()
            .expect("history poisoned")
            .conversation(&request.request_id)
            .summary();
        let saved_backend =
            crate::ea::ea_state_dir(target.ea_id, &target.omar_dir).join("assistant-command");
        if conversation.message_count == 0 && !saved_backend.try_exists()? {
            crate::manager::write_private_file(&saved_backend, backend_command.as_bytes())?;
            *target.command.lock().expect("command poisoned") = backend_command;
        }
        let prompt = format!(
            "{}\n\nWork on this in our OMAR chat. Use the context that is already available. Ask a focused follow-up question when the answer would change the work, and continue after I answer. When multiple agents or steps would help, propose a workflow with a clear result and a way to check it.",
            starter.prompt,
        );
        Ok(json!({ "conversation": conversation, "prompt": prompt }))
    })())
}

//! Read one publication for an open snapshot or validate a read-only rename preview.
use super::*;

impl LspEffectExecutor {
    pub(super) fn await_diagnostics(
        &mut self,
        uri: &str,
        version: i32,
        deadline: Instant,
    ) -> Result<Value, LspError> {
        // Servers do not advertise whether they will publish. Reserve time for didClose.
        let mut budget = FrameBudget::query(self.server.output_limit_bytes);
        let wait = (remaining(deadline)? / 2).min(Duration::from_secs(3));
        budget.publication_deadline = Some(deadline_after(wait));
        let cancellation = self.cancellation.clone();
        loop {
            match self.next_message(deadline, &cancellation, &mut budget)? {
                IncomingMessage::Notification {
                    method,
                    params: Some(params),
                } if method == "textDocument/publishDiagnostics"
                    && params["uri"] == uri
                    && params["version"].as_i64() == Some(i64::from(version)) =>
                {
                    return Ok(json!({"kind": "full", "items": params["diagnostics"]}));
                }
                IncomingMessage::Notification { .. } => {}
                IncomingMessage::Response { .. } => {
                    return Err(LspError::InvalidResponse(
                        "unexpected response while waiting for published diagnostics".to_owned(),
                    ));
                }
                IncomingMessage::Request { .. } => unreachable!("server requests are handled"),
            }
        }
    }
}

pub(super) fn validate_rename(
    result: &Value,
    source: &str,
    source_version: Option<i32>,
    text: &str,
) -> Result<(), LspError> {
    if result.is_null() {
        return Ok(());
    }
    let mut positions = Vec::new();
    let mut check = |uri: &str, edits: &Value| {
        let is_source = workspace_uri(&validate_workspace_uri(uri)?) == source;
        let edits = edits
            .as_array()
            .ok_or_else(|| LspError::InvalidResponse("rename edits must be an array".to_owned()))?;
        for edit in edits {
            let range = validate_range(&edit["range"], "rename range")?;
            if is_source {
                positions.extend(range);
            }
            if !edit["newText"].is_string() {
                return Err(LspError::InvalidResponse(
                    "rename edit needs newText".to_owned(),
                ));
            }
        }
        Ok(())
    };
    match (result.get("changes"), result.get("documentChanges")) {
        (Some(Value::Object(changes)), None) => {
            for (uri, edits) in changes {
                check(uri, edits)?;
            }
        }
        (None, Some(Value::Array(changes))) => {
            for change in changes {
                if change.get("kind").is_some() {
                    return Err(LspError::InvalidResponse(
                        "rename preview supports text edits only".to_owned(),
                    ));
                }
                let document = &change["textDocument"];
                let uri = required_uri(document, "uri")?;
                let version = document.get("version").ok_or_else(|| {
                    LspError::InvalidResponse("rename document version is missing".to_owned())
                })?;
                if !version.is_null()
                    && !(uri == source
                        && source_version.is_some_and(|v| version.as_i64() == Some(i64::from(v))))
                {
                    return Err(LspError::InvalidResponse(
                        "rename refers to an unknown document version".to_owned(),
                    ));
                }
                check(uri, &change["edits"])?;
            }
        }
        _ => {
            return Err(LspError::InvalidResponse(
                "expected a rename preview with changes or documentChanges".to_owned(),
            ));
        }
    }
    validate_positions(text, &mut positions)
        .map_err(|reason| LspError::InvalidResponse(format!("rename range {reason}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_preview_checks_file_identity_and_operation_kind() {
        let uri = "file:///workspace/src/main.rs";
        let mut preview =
            json!({"documentChanges":[{"textDocument":{"uri":uri,"version":3},"edits":[]}]});
        validate_rename(&preview, uri, Some(3), "").unwrap();
        assert!(validate_rename(&preview, uri, Some(4), "").is_err());
        preview["documentChanges"][0] =
            json!({"kind":"rename","oldUri":uri,"newUri":"file:///workspace/lib.rs"});
        assert!(validate_rename(&preview, uri, Some(3), "").is_err());
        assert!(matches!(
            validate_rename(&json!({"changes":{"file:///lib.rs":[]}}), uri, None, ""),
            Err(LspError::OutOfScopeUri(_))
        ));
    }
}

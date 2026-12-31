use crate::scripted_tools::ScriptedProvider;
use codepursuit::{CliOptions, RunExit, SessionRuntime, serve_cli};
use std::io::{self, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

pub fn approval_code(screen: &str) -> Option<&str> {
    let (_, choices) = screen.rsplit_once("Approval code: ")?;
    let code = choices.lines().next()?;
    assert!(
        code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()),
        "{screen}"
    );
    Some(code)
}

struct ApprovalScreen<'a> {
    bytes: Vec<u8>,
    input: Option<UnixStream>,
    decision: &'a str,
}

impl Write for ApprovalScreen<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // Reply once, even if the next tool also asks for approval.
        if self.input.is_some()
            && let Some(code) = approval_code(std::str::from_utf8(&self.bytes).unwrap())
        {
            writeln!(self.input.take().unwrap(), "/{code} {}", self.decision)?;
        }
        Ok(())
    }
}

pub fn approve(
    runtime: &mut SessionRuntime,
    provider: &mut ScriptedProvider,
    commands_before_review: &str,
    decision: &str,
) -> (RunExit, String) {
    let (reader, mut writer) = UnixStream::pair().unwrap();
    reader
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    writeln!(writer, "{commands_before_review}/approval").unwrap();
    let mut screen = ApprovalScreen {
        bytes: Vec::new(),
        input: Some(writer),
        decision,
    };
    let exit = serve_cli(
        runtime,
        provider,
        BufReader::new(reader),
        &mut Vec::new(),
        &mut screen,
        CliOptions {
            attachments: Vec::new(),
            prompt: None,
            interactive: true,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: true,
            local_config_display: None,
        },
    )
    .unwrap();
    let diagnostics = String::from_utf8(screen.bytes).unwrap();
    assert!(screen.input.is_none(), "{diagnostics}");
    (exit, diagnostics)
}

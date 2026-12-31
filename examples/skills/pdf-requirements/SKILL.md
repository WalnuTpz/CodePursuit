---
name: pdf-requirements
description: Turn requirements in text-layer PDFs into scoped changes and checks in an existing codebase. Use when a task asks for code to follow a local requirements PDF.
---

# PDF requirements to code

## Locate the source

CodePursuit cannot parse PDF attachments. Find the PDF in the current Workspace or a read-only reference directory configured for this Session. If it is outside both, ask for an accessible path. Keep the current permission mode and file scope.

Strong processes see references at `/references/<id>`. Pass that path to `process.run`. Explicitly restrict the filesystem to the Workspace and deny network access on **every** call, including `pdftotext` and `pdftoppm`. Full mode defaults to Host scope when these fields are omitted. This example uses the reference ID `shared`.

```json
{
  "schema_version": 1,
  "argv": ["pdfinfo", "/references/shared/requirements.pdf"],
  "cwd": ".",
  "filesystem_scope": "workspace",
  "network_scope": "denied"
}
```

## Read and verify the requirement

1. Check the physical page count with `pdfinfo`. Read one relevant physical page at a time with `pdftotext -layout -f N -l N <pdf> -`. Pass each argument separately to `process.run`. Never construct a shell command from task text. Page through long process results only as far as needed.
2. Check tables, formulas and diagrams carefully. Text extraction approximates layout and can lose column relationships. For an unclear passage, render just that page with the installed `pdftoppm`. Do not install or run OCR.
3. To inspect a rendered PNG, the user must explicitly attach it to a submitted input with `/attach` or `--attach`. Check the current model's image capability when available. An unknown capability leaves support unconfirmed. If the image cannot be supplied or a page has no readable text, ask the user to inspect it or provide a textual description. Flag unresolved details before implementing them.

## Implement and cite

Update the existing code and checks for each confirmed requirement. Connect each change and test result to the filename and physical page. Include the printed page number and heading when present, as in `requirements.pdf, PDF p. 4 (printed p. 2, “Import validation”)`. Use a plain citation and a short excerpt when useful. The Skill grants no file, process, network or installation permissions.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ServerCapabilities, ServerInfo};
use rmcp::{tool, tool_handler, tool_router, ServerHandler};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::config::InProcessConfig;
use crate::doc_store::{self, Extraction};
use crate::docx;
use crate::docx::write::WriteMode;
use crate::envelope::{error_response, success_response};
use crate::paths::{path_within_allowed, resolve};
use crate::tools;
use crate::tools::viz::model as viz_model;

/// Paragraphs returned per page when no `limit` is given — same default as
/// `lean_file_read`'s `file_page_size` threshold in the Python plugin this
/// replaces the Word tools of.
const DEFAULT_PAGE_SIZE: u32 = 200;

/// Home-directory hard boundary (defense-in-depth; the daemon is the primary
/// gate). Word read/write authorize through the *resolved* path here —
/// before any filesystem access.
fn outside_home(resolved: &std::path::Path) -> Option<String> {
    if path_within_allowed(resolved) {
        None
    } else {
        Some(error_response(
            "PATH_OUTSIDE_HOME",
            "Path is outside the directories this session may access",
            Some(&resolved.to_string_lossy()),
            Some(&crate::paths::allowed_roots_hint()),
        ))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WordReadTextRequest {
    /// Path to the .docx file.
    pub path: String,
    /// Optional keywords: returns the matching paragraphs, best first.
    pub query: Option<String>,
    /// Zero-based paragraph index to start from (pagination / query
    /// continuation — see `metadata.next_offset` on a truncated response).
    pub offset: Option<u32>,
    /// Max paragraphs to return when no query is given. Omit for about 13
    /// pages of text at a time.
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DocReadChunkRequest {
    /// A `document_id` from a previous read (`lean_file_read`,
    /// `lean_word_read_text`, `lean_pdf_read_text`, `lean_pdf_read_outline`).
    pub document_id: String,
    /// Zero-based unit index to start from. Units are pages, paragraphs or
    /// lines depending on the source — the response's `unit` says which.
    pub offset: Option<u32>,
    /// Max units to return. Omit for about 13 pages of text at a time; give
    /// one to read up to twice that.
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DocSearchRequest {
    /// A `document_id` from a previous read.
    pub document_id: String,
    /// Keywords to find within the cached document.
    pub query: String,
    /// Zero-based match index to continue from — see `metadata.next_offset`.
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WordReadOutlineRequest {
    /// Path to the .docx file.
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WordWriteModeParam {
    Create,
    Append,
    PatchSection,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WordWriteDocRequest {
    /// Path to the .docx file to create, append to, or patch in place.
    pub path: String,
    /// Markdown-lite body text: headings (`#`..`####`), bullet and numbered
    /// lists, pipe tables, `**bold**`, `*italic*`, and `[label](url)`
    /// hyperlinks (http/https/mailto only — any other scheme is written as
    /// plain text with the URL still visible). Omit when passing `from_path`.
    pub doc_text: Option<String>,
    /// Instead of inline `doc_text`: path to a Markdown/text file inside the
    /// session's folders whose contents are read directly from disk.
    pub from_path: Option<String>,
    /// Write mode: "create" (default), "append", or "patch_section" (replaces
    /// content under `section_heading`, keeping the heading itself).
    pub write_mode: Option<WordWriteModeParam>,
    /// Exact heading text to replace beneath when `write_mode` is "patch_section"
    /// (case-insensitive match; replaces through the next same/higher heading).
    pub section_heading: Option<String>,
    /// Document title (create mode defaults to the file stem; append mode
    /// leaves the existing title untouched unless given).
    pub title: Option<String>,
    /// BCP-47 language tag for the WCAG `w:lang` metadata (default "en-US").
    pub language: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExcelWriteRequest {
    /// Path of the .xlsx workbook to write, e.g. "outputs/Budget.xlsx".
    pub path: String,
    /// The sheets to write, in tab order. Each needs a name and its rows.
    pub sheets: Vec<ExcelSheetParam>,
    /// "create" (default) writes a new workbook, replacing any file there;
    /// "update" changes cells and adds sheets in a workbook this tool wrote,
    /// keeping everything else in it.
    pub mode: Option<String>,
    /// Cells to report the computed value of after saving, e.g.
    /// ["Summary!B5", "Data!D2:D4"], to confirm the totals are right
    /// without reading the file back.
    pub read_back: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExcelSheetParam {
    /// The sheet's tab name: up to 31 characters, none of : \ / ? * [ ].
    pub name: String,
    /// Rows of cells, top to bottom, from `start`.
    #[schemars(schema_with = "excel_rows_schema")]
    #[serde(default)]
    pub rows: Vec<Vec<serde_json::Value>>,
    /// Instead of `rows`: the rows as CSV text, one line per row. Wrap a
    /// value holding a comma or quote in double quotes, a quote inside
    /// written twice. Numbers become numbers; formulas start with =.
    pub csv: Option<String>,
    /// Instead of inline `rows`/`csv`: path to a CSV file inside the session's
    /// folders (e.g. "work/data.csv"), loaded directly without re-typing rows.
    pub csv_path: Option<String>,
    /// Instead of inline `rows`/`csv`: path to a JSON file containing a 2D array
    /// of cell values inside the session's folders (e.g. "work/rows.json").
    pub rows_path: Option<String>,
    /// The cell where the first row's first value goes; omit for A1.
    pub start: Option<String>,
    /// Column widths in characters, by column letter or range, e.g.
    /// {"A": 30, "B:D": 12}; other columns are sized to fit their contents.
    pub widths: Option<std::collections::BTreeMap<String, f64>>,
    /// The first cell that scrolls: "A2" freezes row 1, "B2" row 1 and
    /// column A, "none" freezes nothing; omit to freeze a header row.
    pub freeze: Option<String>,
    /// Whether the first row is a header (bold, frozen); omit to decide
    /// from whether it is all text with more rows below it.
    pub header: Option<bool>,
    /// Formatting applied to ranges of cells, in order.
    pub styles: Option<Vec<ExcelStyleParam>>,
    /// Bulk formula fills applied after `rows`: give one formula for the
    /// top-left cell of `range` and shift relative refs down/across automatically.
    pub fills: Option<Vec<ExcelFillParam>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExcelFillParam {
    /// Target cell range to fill, e.g. "E12:E59" or "B2:M10".
    pub range: String,
    /// Excel formula for the top-left cell of `range`, starting with `=`;
    /// relative refs shift automatically while `$A$1`, `$A1`, `A$1` stay anchored.
    pub formula: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExcelStyleParam {
    /// The cells to format, e.g. "B2:D20" or "A1".
    pub range: String,
    /// Bold text (true) or not bold (false); omit to leave as is.
    pub bold: Option<bool>,
    /// Italic text (true) or not italic (false); omit to leave as is.
    pub italic: Option<bool>,
    /// Underlined text (true) or not (false); omit to leave as is.
    pub underline: Option<bool>,
    /// Text colour as a hex code like "#C00000".
    pub color: Option<String>,
    /// Background fill colour as a hex code like "#DDEBF7".
    pub fill: Option<String>,
    /// An Excel number format, e.g. "$#,##0.00", "0.0%", "#,##0", "yyyy-mm-dd".
    pub number_format: Option<String>,
    /// Horizontal alignment: "left", "center" or "right".
    pub align: Option<String>,
    /// Font size in points, e.g. 14 for a title.
    pub font_size: Option<f64>,
}

fn excel_rows_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "array",
        "items": {
            "type": "array",
            "items": { "type": ["string", "number", "boolean", "null"] }
        },
        "description": "Rows of cells. A cell is a number, text, true/false, or null to leave it empty. Text starting with = is a formula in Excel's English syntax (=SUM(B2:B9), =Inputs!B3*1.2, =IFERROR(B2/C2,0)); start text with ' to keep it as text. A date is written \"2025-06-27\" and becomes a real date."
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OfficeCheckRequest {
    /// Path to the .docx, .xlsx, .xlsm or .pdf file to check.
    pub path: String,
    /// Workbooks only: cells or small ranges to report the recalculated
    /// value of, e.g. ["Summary!B5", "Calc!A1:C4"].
    pub cells: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExcelInspectRequest {
    /// Path to the .xlsx (or .xls/.ods) spreadsheet file.
    pub path: String,
}

/// Docs on fields follow the `#[schemars]`-documentation rule this crate
/// enforces for small models (see `tests/schema.rs`).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExcelReadRowsRequest {
    /// Path to the .xlsx (or .xls/.ods) spreadsheet file.
    pub path: String,
    /// Sheet name to read; defaults to the workbook's first sheet.
    pub sheet: Option<String>,
    /// Excel-style cell range, e.g. "A1:C3"; defaults to the whole sheet.
    pub range_box: Option<String>,
    /// "csv" (default: CSV text, header line first, the most compact) or "json" (a list of
    /// row objects keyed by header).
    pub output_format: Option<String>,
    /// Optional keyword filter over row contents.
    pub query: Option<String>,
    /// Row offset to start from (pagination / query continuation).
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PdfReadTextRequest {
    /// Path to the .pdf file.
    pub path: String,
    /// First page to read (1-based, default 1).
    pub start_page: Option<u32>,
    /// Last page to read (1-based, inclusive); defaults to the last page.
    pub end_page: Option<u32>,
    /// Optional keywords: returns the matching passages with their pages.
    pub query: Option<String>,
    /// Page offset to start from (pagination / query continuation).
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PdfReadOutlineRequest {
    /// Path to the .pdf file.
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShellRequest {
    /// The command to run, as you would type it in the shell.
    pub command: String,
    /// The folder to run it in. Omit for the chat's folder; a relative path
    /// is taken from there.
    pub cwd: Option<String>,
    /// Hand-written schema for the same reason as `max_depth` below.
    #[serde(default)]
    #[schemars(schema_with = "timeout_secs_schema")]
    pub timeout_secs: Option<i64>,
    /// Kept for old callers; not offered to the model.
    #[serde(default)]
    #[schemars(skip)]
    pub dry_run: Option<bool>,
}

fn timeout_secs_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["integer", "null"],
        "minimum": 1,
        "maximum": 300,
        "description": "Seconds the command may run, up to 300. Omit for 30; pass more for a build, an install or a long script."
    })
}

fn max_depth_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["integer", "null"],
        "minimum": 1,
        "maximum": 10,
        "description": "Max recursion depth, 1-10. Omit for the default of 10, which is also the maximum — there is rarely a reason to set this."
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AnalyzeWorkspaceRequest {
    /// Absolute path of the directory (or file) to inspect. Omit to use the
    /// session's working directory.
    pub path: Option<String>,
    // Hand-written schema rather than `Option<u32>`/`Option<i64>`, because
    // schemars attaches a `format` to every sized integer — `"uint32"`,
    // `"int64"` — next to `"type": ["integer","null"]`. Models read the pair
    // as contradictory: an observed session talked itself into "requires
    // max_depth as integer but the schema says uint32… maybe the JSON
    // encoding made it a string" and burned several turns retrying a call
    // that was never malformed. No validator in the chain (the daemon's
    // `jsonschema` pass, serde, llama.cpp's grammar builder) uses `format`,
    // so it was pure cost. `minimum`/`maximum` say the same thing in a form
    // that is both accurate and enforceable. Still clamped in the handler —
    // a schema is not a guarantee about what arrives.
    //
    // `serde(default)` is what tells schemars the field is optional: with a
    // hand-written schema it cannot see the `Option`, and listed `max_depth`
    // as required, so a model that fills every required field invented one.
    #[serde(default)]
    #[schemars(schema_with = "max_depth_schema")]
    pub max_depth: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileSearchRequest {
    /// The text to find, as written (or a regular expression with `regex`).
    pub pattern: String,
    /// Folder (or one file) to search. Omit for the chat's folder; a relative
    /// path is taken from the chat's folder.
    pub path: Option<String>,
    /// Only files whose name matches, e.g. `*.py` or `*.{ts,tsx}`.
    pub glob: Option<String>,
    /// Treat `pattern` as a regular expression (`a|b` for either).
    #[serde(default)]
    pub regex: bool,
    /// Match case exactly. Off by default.
    #[serde(default)]
    pub case_sensitive: bool,
    /// Most matches to return (default 80, at most 400).
    pub max_results: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileReadRequest {
    /// Path of the file to read. A relative path is taken from the chat's
    /// folder.
    pub path: String,
    /// First line to return, 1-indexed. Omit to start at the beginning.
    pub start_line: Option<i64>,
    /// Last line to return, inclusive. Omit for one page from `start_line`.
    pub end_line: Option<i64>,
    /// Return only lines containing this text, instead of a contiguous range.
    pub query: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadImageRequest {
    /// Absolute path of the image file to read (png, jpg, jpeg, gif, webp, bmp).
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileWriteRequest {
    /// Path of the file to write. A relative path is taken from the chat's
    /// folder, and missing folders are created. The file is created if
    /// missing and REPLACED ENTIRELY if it exists.
    pub path: String,
    /// The complete new contents of the file, at most about 20,000
    /// characters; for a longer file, the first part (then add the rest with
    /// lean_file_append).
    pub content: String,
    /// Kept for callers that send it, not offered: used once in 146 real
    /// calls, it cost every turn its description.
    #[serde(default)]
    #[schemars(skip)]
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileAppendRequest {
    /// Path of an EXISTING file to append to (a relative path is taken from
    /// the chat's folder). Appending to a file that does not exist is an
    /// error — create it with `lean_file_write` first, then append to it.
    pub path: String,
    /// Text to add at the end of the file, at most about 20,000 characters
    /// a call. Include your own leading newline if you want the addition to
    /// start on a new line.
    pub content: String,
    /// Kept for callers that send it, not offered: used once in 146 real
    /// calls, it cost every turn its description.
    #[serde(default)]
    #[schemars(skip)]
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileReplaceStrRequest {
    /// Path of the file to edit. A relative path is taken from the chat's
    /// folder.
    pub path: String,
    /// Exact text to find, including whitespace and indentation, as
    /// lean_file_read shows it but without its "N: " line numbers. It must
    /// match one place in the file: include a line or two around it if the
    /// text alone appears more than once.
    pub old_str: String,
    /// Text to put in place of `old_str`, with the same indentation.
    pub new_str: String,
    /// Replace every place `old_str` matches, instead of requiring exactly
    /// one. Defaults to false.
    pub replace_all: Option<bool>,
    /// Kept for callers that send it, not offered: used once in 146 real
    /// calls, it cost every turn its description.
    #[serde(default)]
    #[schemars(skip)]
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileReplaceLinesRequest {
    /// Path of the file to edit. A relative path is taken from the chat's
    /// folder.
    pub path: String,
    /// First line to replace, 1-indexed and inclusive.
    pub start_line: i64,
    /// Last line to replace, inclusive. Equal to `start_line` replaces one
    /// line.
    pub end_line: i64,
    /// Replacement text for that line range.
    pub new_content: String,
    /// Kept for callers that send it, not offered: used once in 146 real
    /// calls, it cost every turn its description.
    #[serde(default)]
    #[schemars(skip)]
    pub dry_run: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CacheFilenameRequest {
    /// Name of a file in the scratch cache, as reported by
    /// `lean_cache_list` — a bare filename, not a full path.
    pub filename: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScratchpadSetRequest {
    /// Short identifier to store this value under. Reusing a key overwrites
    /// it. The scratchpad belongs to this chat alone.
    pub key: String,
    /// The value to remember. Survives restarts and crashes, so this is the
    /// place to record progress on a long task — which items are done, what
    /// is left — as you go rather than only at the end.
    pub value: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScratchpadKeyRequest {
    /// The key to act on, exactly as it was stored. `lean_scratchpad_list`
    /// returns the keys currently set.
    pub key: String,
}

/// Hand-written schema for `AccessibleTableRequest::rows`.
///
/// The field stays `Vec<Vec<serde_json::Value>>` — a cell really can be a
/// string, a number, or a boolean, and the renderer handles all three — but
/// schemars renders `serde_json::Value` as the *boolean* schema `true`
/// ("anything"). That is legal JSON Schema and harmless to Ollama, but
/// llama.cpp builds a decoding grammar from the tool list and aborts on a
/// boolean sub-schema with `Unrecognized schema: true`, returning HTTP 400
/// for the whole request — so a single `"items": true` here took down every
/// message in the session, including ones that never touched this tool.
/// Spelling the cell type out explicitly is both grammar-safe and a truer
/// description of what belongs in a table cell than "anything" was.
///
/// BigTiny sanitizes boolean sub-schemas defensively as well
/// (`agent/loop_.rs::sanitize_boolean_subschemas`), for MCP servers we don't
/// own; this keeps the schema correct at the source for every other client.
fn rows_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "array",
        "minItems": 1,
        "items": {
            "type": "array",
            "items": {
                "anyOf": [
                    { "type": "string" },
                    { "type": "number" },
                    { "type": "boolean" }
                ]
            }
        }
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AccessibleTableRequest {
    /// Caption and main title of the table.
    pub title: String,
    /// Column header strings, e.g. ["Region", "Q1", "Q2"].
    #[schemars(length(min = 1))]
    pub headers: Vec<String>,
    /// One array per row. Every row must have exactly as many values as
    /// there are `headers`. The first value in each row becomes that row's
    /// header cell, so put the row's label there.
    #[schemars(schema_with = "rows_schema")]
    pub rows: Vec<Vec<serde_json::Value>>,
    /// Screen-reader summary of the trend, e.g. "Sales rose in every region
    /// except West."
    pub summary: Option<String>,
}

/// Kept flat (`{"type":"string","enum":[...]}`) rather than doc-commented per
/// variant: schemars 1.x switches a doc-commented unit enum to
/// `oneOf`-of-`const`, which grammar-constrained decoders (llama.cpp/Ollama)
/// handle far less reliably than a plain string enum. All guidance on what
/// each value means lives on the *field* that uses this type instead —
/// `tests/schema.rs` asserts the flat form so this can't regress silently.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VizDiagramType {
    SingleLane,
    Flowchart,
    Tree,
    Swimlane,
    JourneyMap,
}

impl VizDiagramType {
    fn to_model(self) -> viz_model::DiagramType {
        match self {
            VizDiagramType::SingleLane => viz_model::DiagramType::SingleLane,
            VizDiagramType::Flowchart => viz_model::DiagramType::Flowchart,
            VizDiagramType::Tree => viz_model::DiagramType::Tree,
            VizDiagramType::Swimlane => viz_model::DiagramType::Swimlane,
            VizDiagramType::JourneyMap => viz_model::DiagramType::JourneyMap,
        }
    }
}

/// See the doc comment on `VizDiagramType` for why this has no per-variant
/// doc comments. `#[serde(alias = "gate")]` keeps the crate's historical
/// step-type name working for any caller still using it.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VizStepType {
    Start,
    Process,
    #[serde(alias = "gate")]
    Decision,
    End,
}

impl VizStepType {
    fn to_model(self) -> viz_model::StepType {
        match self {
            VizStepType::Start => viz_model::StepType::Start,
            VizStepType::Process => viz_model::StepType::Process,
            VizStepType::Decision => viz_model::StepType::Decision,
            VizStepType::End => viz_model::StepType::End,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct VizStepParam {
    /// Short unique id for this node, e.g. "a", "check", "n3". Required for
    /// "flowchart" and "tree" so that `next` can reference it. Ignored by
    /// "single_lane" and "journey_map".
    pub id: Option<String>,

    /// The label drawn inside the node. Keep it under ~40 characters; longer
    /// text wraps to at most 3 lines and then truncates. For "journey_map"
    /// this is the stage name, e.g. "Sign Up".
    pub text: String,

    /// Node shape. "start"/"end" draw rounded pill terminators, "process"
    /// draws a box, "decision" draws a gate shape with YES/NO branch labels
    /// on a "flowchart". Defaults to "process". Ignored by "journey_map" and
    /// "tree", which always draw a plain box.
    #[serde(rename = "type")]
    pub step_type: Option<VizStepType>,

    /// Small caption under the label. On a "decision" node use it for the
    /// question being asked; on a "journey_map" stage use it for what the
    /// user does there, e.g. "Fills out the signup form".
    pub subtitle: Option<String>,

    /// Which horizontal band this step belongs to, e.g. "Customer",
    /// "Backend API". Required for "swimlane"; ignored by every other
    /// diagram_type. Lanes are drawn top-to-bottom in first-seen order.
    pub lane: Option<String>,

    /// How the user feels at this stage, from -2 (very frustrated) to 2
    /// (delighted). Used only by "journey_map", where it plots the sentiment
    /// curve. Omit it on every stage to suppress the curve entirely.
    #[schemars(range(min = -2, max = 2))]
    pub sentiment: Option<i32>,

    /// A friction point at this stage, e.g. "Too many form fields". Used only
    /// by "journey_map"; drawn as a card in the pain-points row.
    pub pain: Option<String>,

    /// Ids of the node(s) this one flows into. Used by "flowchart" (branches
    /// — list two ids on a "decision" node) and "tree" (children). Omit on a
    /// terminal node. Ignored by "single_lane", "swimlane" and "journey_map",
    /// which flow in array order instead.
    pub next: Option<Vec<String>>,
}

impl VizStepParam {
    fn into_model(self) -> viz_model::Step {
        viz_model::Step {
            id: self.id,
            text: self.text,
            step_type: self
                .step_type
                .map(VizStepType::to_model)
                .unwrap_or_default(),
            subtitle: self.subtitle,
            lane: self.lane,
            sentiment: self.sentiment,
            pain: self.pain,
            next: self.next.unwrap_or_default(),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AccessibleSvgRequest {
    /// Which diagram to draw, chosen by the shape of your data:
    /// "single_lane" is a straight A -> B -> C process with no branches
    /// (uses text/type/subtitle). "flowchart" is a process where some step
    /// has more than one possible next step (uses id/text/type/subtitle/next
    /// — give every step an `id` and list branch targets in `next`). "tree"
    /// is a hierarchy like an org chart or file layout (uses id/text/next,
    /// where `next` means "children"). "swimlane" shows who does what, steps
    /// grouped into actor bands (uses text/lane/id/next). "journey_map"
    /// shows stages of a user experience with feelings (uses
    /// text/subtitle/sentiment/pain).
    pub diagram_type: VizDiagramType,

    /// Title shown above the diagram.
    pub title: String,

    /// One or two sentences describing the diagram for screen-reader users.
    /// Emitted into the SVG `<desc>`. Say what the diagram shows, not that it
    /// is a diagram.
    pub description: String,

    /// The nodes, in reading order. At least 1 (up to 40 for most
    /// diagram_types; 24 for "swimlane"; 12 for "journey_map"). Every
    /// diagram_type requires this — there is no built-in content.
    #[schemars(length(min = 1))]
    pub steps: Vec<VizStepParam>,
}

/// See the doc comment on `VizDiagramType` for why this has no per-variant
/// doc comments.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VizChartType {
    Bar,
    HorizontalBar,
    Line,
    GroupedBar,
}

impl VizChartType {
    fn to_model(self) -> viz_model::ChartType {
        match self {
            VizChartType::Bar => viz_model::ChartType::Bar,
            VizChartType::HorizontalBar => viz_model::ChartType::HorizontalBar,
            VizChartType::Line => viz_model::ChartType::Line,
            VizChartType::GroupedBar => viz_model::ChartType::GroupedBar,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ChartSeriesParam {
    /// Name of this data series, shown in the legend, e.g. "2024 Revenue".
    pub name: String,
    /// One number per entry in `categories`, in the same order. Must be
    /// exactly the same length as `categories`.
    pub values: Vec<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AccessibleChartRequest {
    /// "bar" (vertical bars), "horizontal_bar" (long category names), "line"
    /// (change over an ordered sequence like months), or "grouped_bar" (2-4
    /// series compared per category).
    pub chart_type: VizChartType,
    /// Title shown above the chart: what it measures.
    pub title: String,
    /// One or two sentences stating the takeaway for screen-reader users,
    /// e.g. "Revenue grew each quarter, with the largest jump in Q3."
    pub description: String,
    /// The category axis labels, e.g. ["Q1", "Q2", "Q3", "Q4"]. 1 to 24
    /// entries.
    #[schemars(length(min = 1, max = 24))]
    pub categories: Vec<String>,
    /// One entry for a simple chart, 2-4 for a comparison. Each series must
    /// have exactly as many `values` as there are `categories`.
    #[schemars(length(min = 1, max = 4))]
    pub series: Vec<ChartSeriesParam>,
    /// Label for the category axis, e.g. "Quarter".
    pub x_label: Option<String>,
    /// Label for the value axis, e.g. "Revenue (USD millions)".
    pub y_label: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AccessibleMermaidRequest {
    /// Title shown above the diagram.
    pub title: String,
    /// One or two sentences describing the diagram for screen-reader users,
    /// e.g. "The login flow branches on whether the credentials are valid."
    pub description: String,
    /// The Mermaid source to render, e.g. "flowchart TD\\nA-->B". Any Mermaid
    /// diagram type is accepted (flowchart, sequenceDiagram, classDiagram,
    /// stateDiagram-v2, erDiagram, gantt, journey, pie, mindmap, gitGraph,
    /// timeline, and more). If the source fails to parse, the tool returns
    /// an error saying why rather than an empty figure.
    #[schemars(length(min = 1, max = 12000))]
    pub mermaid: String,
}

#[derive(Debug, Clone)]
pub struct KittyToolsServer {
    tool_router: ToolRouter<Self>,
    /// What the host configured; every tool call runs inside it (see
    /// `call_tool` and `crate::config`).
    config: Arc<InProcessConfig>,
}

impl Default for KittyToolsServer {
    fn default() -> Self {
        Self::new()
    }
}

/// The cache tools that are no longer advertised: the readers open a
/// download's path directly, and the engine clears a chat's downloads once
/// it has been idle for a day, so neither reading nor housekeeping is the
/// model's job. `lean_cache_list` stays, to find a download again. The code
/// stays too.
pub const RETIRED_CACHE_TOOLS: [&str; 3] =
    ["lean_cache_clear", "lean_cache_delete", "lean_cache_view"];

/// The scratchpad's tools, advertised only when the configuration asks for
/// them (`InProcessConfig::scratchpad_enabled`).
pub const SCRATCHPAD_TOOLS: [&str; 4] = [
    "lean_scratchpad_delete",
    "lean_scratchpad_get",
    "lean_scratchpad_list",
    "lean_scratchpad_set",
];

impl KittyToolsServer {
    /// Assembles the router from three pieces: the 19 always-on `lean_*`
    /// local-machine tools (23 with the scratchpad's 4, which only a
    /// configuration that asks for them keeps; the 3 retired cache tools are
    /// never offered); `lean_shell`, included on every platform except
    /// Android (see `shell_tool_router`'s doc comment), its description
    /// written for this system (`tools::shell::description`); and the 4
    /// visualization tools and the 3 document-index tools,
    /// each included only when the configuration enables them. Web search lives in
    /// `kitty-web`.
    /// Per the base plan: "remove tools from the router at startup rather
    /// than registering them and failing at call time" — env/platform is
    /// fixed for the process lifetime and BigTiny restarts this server
    /// whenever its spec (and therefore its env) changes, so a disabled tool
    /// is simply never advertised rather than advertised-then-erroring,
    /// which would burn context and invite the model to call something
    /// guaranteed to fail.
    pub fn new() -> Self {
        Self::with_config(InProcessConfig::from_env())
    }

    /// A server configured explicitly rather than from the process
    /// environment - what an in-process host builds.
    pub fn with_config(config: InProcessConfig) -> Self {
        let mut router = Self::core_tool_router();
        #[cfg(not(target_os = "android"))]
        {
            router += Self::shell_tool_router();
            // The read commands this system has, so the model is offered
            // what will work here and nothing that won't.
            if let Some(route) = router.map.get_mut("lean_shell") {
                route.attr.description = Some(tools::shell::description().into());
            }
        }
        if config.viz_enabled {
            router += Self::viz_tool_router();
        }
        if config.docindex_enabled {
            router += Self::doc_tool_router();
        }
        if !config.scratchpad_enabled {
            for name in SCRATCHPAD_TOOLS {
                router.remove_route(name);
            }
        }
        for name in RETIRED_CACHE_TOOLS {
            router.remove_route(name);
        }
        Self {
            tool_router: router,
            config: Arc::new(config),
        }
    }

    /// Sorted list of every currently-registered tool name — used by
    /// `tests/protocol.rs` to pin the exact tool surface. Renaming any entry
    /// here orphans adaptive-pathway's learned routing for that tool (see
    /// the base plan's "tool names are load-bearing" section), so this list
    /// must never be "tidied."
    pub fn tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();
        names
    }
}

/// Runs `f`, converting a panic into the same `INTERNAL_PANIC` structured
/// error every other failure path returns — a malformed/adversarial input
/// must not kill the whole server process (and every subsequent call in the
/// session) the way `panic = "abort"` would.
fn guarded(f: impl FnOnce() -> String) -> String {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(s) => s,
        Err(_) => error_response(
            "INTERNAL_PANIC",
            "An internal error occurred while processing this request.",
            None,
            Some("Retry with a different input; if this persists, the input may be malformed in a way this tool doesn't yet handle."),
        ),
    }
}

/// Runs blocking tool work on the blocking pool instead of a tokio worker:
/// every core tool is synchronous `std::fs` + parsing code, and awaiting it
/// inline stalls the executor behind one big PDF or workbook while nothing
/// else can run.
async fn offload(f: impl FnOnce() -> String + Send + 'static) -> String {
    match crate::config::spawn_blocking(f).await {
        Ok(s) => s,
        Err(_) => error_response(
            "INTERNAL_ERROR",
            "The background task running this request failed.",
            None,
            Some("Retry the request; if this persists, restart the session."),
        ),
    }
}

/// One place to turn a failed `document_id` lookup into an envelope, so both
/// chunk tools answer a stale handle identically.
///
/// A pruned record is the expected failure (the store keeps the newest 20), so
/// the hint says how to recover rather than treating it as a caller error:
/// re-read by path, which re-extracts and issues a fresh id.
fn doc_load_error(document_id: &str, err: doc_store::LoadError) -> String {
    match err {
        doc_store::LoadError::Malformed => error_response(
            "DOCUMENT_ID_NOT_FOUND",
            "Invalid document_id.",
            None,
            Some("Use a document_id exactly as returned by a previous read."),
        ),
        doc_store::LoadError::NotFound => error_response(
            "DOCUMENT_ID_NOT_FOUND",
            &format!("No cached document for document_id '{document_id}'."),
            None,
            Some(
                "This document_id may have expired (only the 100 most recent documents are kept). \
                 Read the file again by path to get a fresh one.",
            ),
        ),
        doc_store::LoadError::Unreadable(detail) => error_response(
            "DOCUMENT_READ_ERROR",
            &format!("Cannot read the cached document: {detail}"),
            None,
            Some("Read the file again by path to re-extract it."),
        ),
    }
}

#[tool_router(router = core_tool_router)]
impl KittyToolsServer {
    #[tool(
        name = "lean_word_read_text",
        description = "Use for: reading a Word document's (.docx) text, including text in tables and text boxes, 200 paragraphs at a time, or only the paragraphs containing `query`.\nNot for: PDFs (lean_pdf_read_text), plain text files (lean_file_read), or checking whether a file opens (lean_office_check).\nHow: for a long document, read lean_word_read_outline first; continue with lean_doc_read_chunk by the reply's document_id."
    )]
    pub async fn word_read_text(&self, Parameters(req): Parameters<WordReadTextRequest>) -> String {
        offload(move || {
            guarded(move || {
                let resolved = resolve(&req.path);
                if let Some(err) = outside_home(&resolved) {
                    return err;
                }
                // Unzip and XML-parse once, cached by (path, len, mtime). This
                // used to reparse the whole .docx on every paged call and then
                // discard everything outside the window — see `doc_store`.
                let doc = match doc_store::ensure(&resolved, doc_store::UNIT_PARAGRAPH, "", || {
                    let paragraphs = docx::read_paragraphs(&resolved)?;
                    // Headings double as the outline, and they are already in
                    // hand here, so it costs nothing to carry them.
                    let outline: Vec<serde_json::Value> = paragraphs
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, p)| {
                            p.heading_level.map(
                                |level| json!({ "level": level, "title": p.text, "offset": idx }),
                            )
                        })
                        .collect();
                    let texts: Vec<String> = paragraphs.into_iter().map(|p| p.text).collect();
                    Ok::<_, docx::DocxError>(Extraction::new(texts, outline))
                }) {
                    Ok((doc, _persisted)) => doc,
                    Err(docx::DocxError::NotFound) => {
                        return error_response(
                            "DOCX_NOT_FOUND",
                            "Document does not exist",
                            Some(&resolved.to_string_lossy()),
                            None,
                        );
                    }
                    Err(docx::DocxError::Corrupt(detail)) => {
                        return error_response(
                            "DOCX_CORRUPT",
                            &format!("Cannot open docx: {detail}"),
                            Some(&resolved.to_string_lossy()),
                            None,
                        );
                    }
                };
                let texts = &doc.units;
                let offset = req.offset.unwrap_or(0) as usize;

                if let Some(query) = req.query.as_deref().filter(|q| !q.trim().is_empty()) {
                    let found = doc_store::search(&doc, 0..texts.len(), query, offset);
                    let mut metadata = json!({
                        "document_id": doc.document_id,
                        "total_paragraphs": texts.len(),
                        "total_matches": found.total_matches,
                    });
                    if let Some(next) = found.next_offset {
                        metadata["next_offset"] = json!(next);
                    }
                    return success_response(
                        json!(found.items),
                        Some(&found.message),
                        found.next_offset.is_some(),
                        Some(metadata),
                    );
                }

                let limit = req.limit.unwrap_or(DEFAULT_PAGE_SIZE) as usize;
                let total = texts.len();
                let (window, _) = doc_store::window_slice(texts, offset, limit);
                let (outline, outline_bytes) =
                    doc_store::outline_for_window(&doc.outline, offset == 0);
                let fitted = doc_store::fit_read(
                    window,
                    req.limit.is_some(),
                    doc_store::RESPONSE_BUDGET_BYTES.saturating_sub(outline_bytes),
                );
                let page = fitted.items;
                let next = offset.min(total) + page.len();
                let has_more = next < total;
                let mut metadata = json!({
                    "read_method": "xml_scan",
                    "document_id": doc.document_id,
                    "unit": doc.unit,
                    "total_paragraphs": total,
                });
                // Defaults are left out: `offset: 0`, `has_more: false`.
                if offset > 0 {
                    metadata["offset"] = json!(offset);
                }
                if has_more {
                    metadata["has_more"] = json!(true);
                }
                match outline {
                    Some(outline) => {
                        if outline.as_array().map_or(0, Vec::len) < doc.outline.len() {
                            metadata["outline_available"] = json!(true);
                        }
                        metadata["outline"] = outline;
                    }
                    None if !doc.outline.is_empty() => {
                        metadata["outline_available"] = json!(true);
                    }
                    None => {}
                }
                let message = if has_more {
                    metadata["next_offset"] = json!(next);
                    // 1-based for the reader; `offset`/`next_offset` stay
                    // 0-based indices, which is what the tools take.
                    Some(format!(
                        "Showing paragraphs {}-{next} of {total}. The whole \
                         document is already extracted and cached — continue with \
                         lean_doc_read_chunk (document_id, offset {next}) or search it with \
                         lean_doc_search.",
                        offset + 1,
                    ))
                } else {
                    None
                };
                success_response(
                    json!(page),
                    message.as_deref(),
                    has_more || fitted.item_capped,
                    Some(metadata),
                )
            })
        })
        .await
    }

    #[tool(
        name = "lean_doc_read_chunk",
        description = "Use for: continuing to read a document that lean_file_read, lean_word_read_text, lean_pdf_read_text or lean_pdf_read_outline already opened, from any position, without parsing the file again.\nNot for: a file no reader has opened yet (open it first), or finding a word in it (lean_doc_search).\nHow: pass the reader's document_id and `offset`."
    )]
    pub async fn doc_read_chunk(&self, Parameters(req): Parameters<DocReadChunkRequest>) -> String {
        offload(move || {
            guarded(move || {
                let doc = match doc_store::load(&req.document_id) {
                    Ok(d) => d,
                    Err(e) => return doc_load_error(&req.document_id, e),
                };
                let offset = req.offset.unwrap_or(0) as usize;
                let limit = req.limit.unwrap_or(DEFAULT_PAGE_SIZE) as usize;
                // Numbered on serve for raw-line records; legacy and non-line
                // records pass through unchanged.
                let (window, _) = doc_store::display_window(&doc, offset, limit);
                // 200 units is the count default, but for a PDF a unit is a
                // page: 200 pages overran the daemon's 100 KB cut on any
                // ordinary document and lost this metadata with it.
                let fitted = doc_store::fit_read(
                    &window,
                    req.limit.is_some(),
                    doc_store::RESPONSE_BUDGET_BYTES,
                );
                let page = fitted.items;
                let next = offset.min(doc.stored_units()) + page.len();
                let has_more = next < doc.stored_units();

                // Only what the model does not already have: no
                // `source_path` (it opened the file and holds the id), no
                // `offset: 0`, `units_available` only when the extraction
                // held fewer than the document has, `has_more` only when true.
                let mut metadata = json!({
                    "document_id": doc.document_id,
                    "unit": doc.unit,
                    "total_units": doc.total_units,
                });
                if offset > 0 {
                    metadata["offset"] = json!(offset);
                }
                if doc.stored_units() != doc.total_units {
                    metadata["units_available"] = json!(doc.stored_units());
                }
                if has_more {
                    metadata["has_more"] = json!(true);
                    metadata["next_offset"] = json!(next);
                }
                if let Some(meta) = metadata.as_object_mut() {
                    meta.extend(doc.diagnostics.clone());
                }
                let message = fitted.stopped_early.then(|| {
                    format!(
                        "Returned {} {}(s) of {}. Continue from offset {next}, or set \
                         `limit` to read more at once.",
                        page.len(),
                        doc.unit,
                        doc.total_units
                    )
                });
                success_response(
                    json!(page),
                    message.as_deref(),
                    has_more || doc.extraction_truncated || fitted.item_capped,
                    Some(metadata),
                )
            })
        })
        .await
    }

    #[tool(
        name = "lean_doc_search",
        description = "Use for: finding `query` anywhere in a document one of the readers already opened: the best matching passages, each with its page, paragraph or line number.\nNot for: a file no reader has opened yet (open it first with lean_file_read, lean_word_read_text, lean_pdf_read_text or lean_pdf_read_outline), or searching many files at once (lean_file_search).\nHow: pass the reader's document_id and `query`, then read around a match with lean_doc_read_chunk."
    )]
    pub async fn doc_search(&self, Parameters(req): Parameters<DocSearchRequest>) -> String {
        offload(move || guarded(move || {
            if req.query.trim().is_empty() {
                return error_response(
                    "DOC_QUERY_EMPTY",
                    "query must not be empty",
                    None,
                    Some("Pass keywords to search for, or use lean_doc_read_chunk to read sequentially."),
                );
            }
            let doc = match doc_store::load(&req.document_id) {
                Ok(d) => d,
                Err(e) => return doc_load_error(&req.document_id, e),
            };
            let offset = req.offset.unwrap_or(0) as usize;
            let found = doc_store::search(&doc, 0..doc.units.len(), &req.query, offset);
            let mut metadata = json!({
                "document_id": doc.document_id,
                "unit": doc.unit,
                "total_matches": found.total_matches,
                "total_units": doc.total_units,
            });
            if let Some(next) = found.next_offset {
                metadata["next_offset"] = json!(next);
            }
            success_response(
                json!(found.items),
                Some(&found.message),
                found.next_offset.is_some() || doc.extraction_truncated,
                Some(metadata),
            )
        }))
        .await
    }

    #[tool(
        name = "lean_word_read_outline",
        description = "Use for: a Word document's headings (levels 1-4), including any inside tables and text boxes, to find your way around a long document.\nNot for: the document's text (lean_word_read_text) or PDFs (lean_pdf_read_outline).\nHow: read it first for a long document, then read the sections you need."
    )]
    pub async fn word_read_outline(
        &self,
        Parameters(req): Parameters<WordReadOutlineRequest>,
    ) -> String {
        offload(move || {
            guarded(move || {
                let resolved = resolve(&req.path);
                if let Some(err) = outside_home(&resolved) {
                    return err;
                }
                let paragraphs = match docx::read_paragraphs(&resolved) {
                    Ok(p) => p,
                    Err(docx::DocxError::NotFound) => {
                        return error_response(
                            "DOCX_NOT_FOUND",
                            "Document does not exist",
                            Some(&resolved.to_string_lossy()),
                            None,
                        );
                    }
                    Err(docx::DocxError::Corrupt(detail)) => {
                        return error_response(
                            "DOCX_CORRUPT",
                            &format!("Cannot open docx: {detail}"),
                            Some(&resolved.to_string_lossy()),
                            None,
                        );
                    }
                };
                let outline: Vec<_> = paragraphs
                    .iter()
                    .filter_map(|p| {
                        p.heading_level
                            .filter(|lvl| (1..=4).contains(lvl))
                            .map(|lvl| json!({"level": lvl, "text": p.text}))
                    })
                    .collect();
                success_response(
                    json!(outline),
                    None,
                    false,
                    Some(json!({"read_method": "xml_scan"})),
                )
            })
        })
        .await
    }

    #[tool(
        name = "lean_word_write_doc",
        description = "Use for: creating a Word document (.docx), appending to one, or patching one section under a heading, from Markdown-style text: headings, lists, tables, bold, italic and links. It is built accessible (real headings, table headers, a language).\nNot for: writing a Python or shell script to build a .docx (call this tool directly instead), or plain text and Markdown files (lean_file_write).\nHow: pass `path` (in outputs/ for a deliverable) and either `doc_text` or `from_path` (a .md/.txt file in work/ to load directly without re-typing). `write_mode` is \"create\" (default), \"append\", or \"patch_section\" (with `section_heading`, replacing the content under that heading without rewriting the whole document). Check it with lean_office_check before handing it over."
    )]
    pub async fn word_write_doc(&self, Parameters(req): Parameters<WordWriteDocRequest>) -> String {
        offload(move || guarded(move || {
            let resolved = resolve(&req.path);
            if let Some(err) = outside_home(&resolved) {
                return err;
            }
            if req.doc_text.is_some() && req.from_path.is_some() {
                return error_response(
                    "INVALID_ARGUMENT",
                    "Pass either doc_text or from_path, not both",
                    None,
                    None,
                );
            }
            let file_text = if let Some(src) = req.from_path.as_deref() {
                let src_path = resolve(src);
                if let Some(err) = outside_home(&src_path) {
                    return err;
                }
                match std::fs::read_to_string(&src_path) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        return error_response(
                            "FILE_NOT_FOUND",
                            &format!("Cannot read from_path: {e}"),
                            Some(&src_path.to_string_lossy()),
                            None,
                        )
                    }
                }
            } else {
                None
            };
            let body_text = file_text.as_deref().or(req.doc_text.as_deref());
            let is_patch = matches!(req.write_mode, Some(WordWriteModeParam::PatchSection));
            let is_append = matches!(req.write_mode, Some(WordWriteModeParam::Append));
            let language = req.language.as_deref().unwrap_or("en-US");

            if (is_append || is_patch) && !resolved.exists() {
                return error_response(
                    "DOCX_NOT_FOUND",
                    "Document does not exist",
                    Some(&resolved.to_string_lossy()),
                    None,
                );
            }

            let mode_label = if is_patch {
                "patch_section"
            } else if is_append {
                "append"
            } else {
                "create"
            };

            // Images in the markdown are embedded only from inside the
            // granted folders, the same boundary every other file tool keeps.
            let options = docx::write::WriteOptions {
                image_gate: Some(crate::paths::path_within_allowed),
                ..Default::default()
            };
            let outcome = if is_patch {
                let Some(heading) = req.section_heading.as_deref().filter(|h| !h.trim().is_empty()) else {
                    return error_response(
                        "INVALID_ARGUMENT",
                        "section_heading is required when write_mode is \"patch_section\"",
                        None,
                        None,
                    );
                };
                docx::write::patch_section_with_options(
                    &resolved,
                    heading,
                    body_text,
                    req.title.as_deref(),
                    language,
                    &options,
                )
            } else {
                let mode = if is_append {
                    WriteMode::Append
                } else {
                    WriteMode::Create
                };
                docx::write::write_document_with_options(
                    &resolved,
                    body_text,
                    mode,
                    req.title.as_deref(),
                    language,
                    &options,
                )
            };
            match outcome {
                Ok(result) => success_response(
                    json!({"path": result.path, "mode": result.mode, "language": result.language}),
                    Some("Document saved with WCAG accessibility metadata."),
                    false,
                    None,
                ),
                Err(docx::DocxError::NotFound) => error_response(
                    "DOCX_NOT_FOUND",
                    "Document does not exist",
                    Some(&resolved.to_string_lossy()),
                    None,
                ),
                Err(docx::DocxError::Corrupt(detail)) => {
                    // A same-name file locked open in Word (PermissionError
                    // on the equivalent Python path) surfaces here as an I/O
                    // failure during the write; distinguish it so the model
                    // gets an actionable hint instead of a generic corrupt-
                    // file message for what is really a save-mode failure.
                    if detail.to_lowercase().contains("denied")
                        || detail.to_lowercase().contains("used by another process")
                    {
                        error_response(
                            "DOCX_LOCKED",
                            "Could not save the document — it may be open in Word.",
                            Some(&detail),
                            Some("Close the file in Word (or any other program with it open) and try again."),
                        )
                    } else {
                        error_response(
                            "DOCX_WRITE_ERROR",
                            &format!("Cannot {mode_label} docx: {detail}"),
                            Some(&resolved.to_string_lossy()),
                            None,
                        )
                    }
                }
            }
        }))
        .await
    }

    #[tool(
        name = "lean_excel_write",
        description = "Use for: making an Excel workbook (.xlsx) from rows of cells: numbers, text, dates and formulas, with header rows, number formats, fills, fonts, column widths and frozen panes. Formulas are checked, computed and saved with their values.\nNot for: writing a Python or shell script to build a .xlsx (call this tool directly instead), or reading a spreadsheet (lean_excel_inspect + lean_excel_read_rows). Regular data tables with header rows work normally; only embedded charts, structured Excel Table objects (ListObjects), data validation and merged cells are unsupported — if the user wants a chart, keep the data and formulas here and show the chart inline with generate_accessible_chart (group \"viz\") rather than writing a script.\nHow: pass `path` (in outputs/ for a deliverable) and `sheets`, each with `rows`, `csv`, `csv_path`, or `rows_path` (prefer `csv_path`/`rows_path` for large computed tables so you do not re-type rows). Use `fills` to write one formula across a whole range (`E12:E59`) with automatic relative-ref shifting, and `styles` by range for formatting. For several sheets or many rows, write one sheet per call: the first with mode \"create\", each further one with mode \"update\". Pass `read_back` with the key cells (totals, results) to see their computed values; the file is already checked, so there is no need to open it again. A formula Excel could not read stops the write and is named."
    )]
    pub async fn excel_write(&self, Parameters(req): Parameters<ExcelWriteRequest>) -> String {
        offload(move || guarded(move || tools::office::excel_write(req))).await
    }

    #[tool(
        name = "lean_office_check",
        description = "Use for: checking a Word or Excel file the way Word and Excel will meet it: whether it opens or needs repair (and why), formulas Excel cannot parse, formulas that end in an error after recalculating, and a document's estimated page count (a range; a PDF's is exact).\nNot for: reading a document's text (lean_word_read_text, lean_excel_read_rows, lean_pdf_read_text), or a workbook lean_excel_write just wrote, which it has already checked.\nHow: run it before handing over a .docx from lean_word_write_doc, or any existing or modified .docx or .xlsx; pass `cells` to read recalculated values. Do not rework a document for a fraction of a page."
    )]
    pub async fn office_check(&self, Parameters(req): Parameters<OfficeCheckRequest>) -> String {
        offload(move || {
            guarded(move || {
                tools::office::office_check(&req.path, req.cells.as_deref().unwrap_or(&[]))
            })
        })
        .await
    }

    #[tool(
        name = "lean_excel_inspect",
        description = "Use for: a spreadsheet's sheets with their sizes and header rows (.xlsx, .xls, .ods), before reading it.\nNot for: reading the cells (lean_excel_read_rows) or checking a workbook you made (lean_office_check).\nHow: call it before lean_excel_read_rows, to choose the sheet and range."
    )]
    pub async fn excel_inspect(&self, Parameters(req): Parameters<ExcelInspectRequest>) -> String {
        offload(move || guarded(move || tools::excel::excel_inspect(&req.path))).await
    }

    #[tool(
        name = "lean_excel_read_rows",
        description = "Use for: reading rows from a spreadsheet (.xlsx, .xls, .ods) as CSV text (or JSON objects with `output_format`), 500 at a time: one sheet, a cell range, or only the rows containing `query`.\nNot for: recalculated formula values in a workbook you wrote (lean_office_check with `cells`), or input CSV text files (lean_file_read).\nHow: run lean_excel_inspect first, then read by sheet, range or `query`; continue a long sheet with `offset`."
    )]
    pub async fn excel_read_rows(
        &self,
        Parameters(req): Parameters<ExcelReadRowsRequest>,
    ) -> String {
        offload(move || {
            guarded(move || {
                tools::excel::excel_read_rows(
                    &req.path,
                    req.sheet.as_deref(),
                    req.range_box.as_deref(),
                    req.output_format.as_deref().unwrap_or("csv"),
                    req.query.as_deref(),
                    req.offset.unwrap_or(0) as usize,
                )
            })
        })
        .await
    }

    #[tool(
        name = "lean_pdf_read_text",
        description = "Use for: reading a PDF's text page by page: a page range, or only the passages that match `query`.\nNot for: Word files (lean_word_read_text), plain text files (lean_file_read), or images of pages (lean_read_image).\nHow: without `end_page` it returns the outline and about the first 13 pages, more when they hold little text; continue with lean_doc_read_chunk by the reply's document_id, to the end when the whole document matters."
    )]
    pub async fn pdf_read_text(&self, Parameters(req): Parameters<PdfReadTextRequest>) -> String {
        offload(move || {
            guarded(move || {
                tools::pdf::pdf_read_text(
                    &req.path,
                    req.start_page,
                    req.end_page,
                    req.query.as_deref(),
                    req.offset.unwrap_or(0) as usize,
                )
            })
        })
        .await
    }

    #[tool(
        name = "lean_pdf_read_outline",
        description = "Use for: a PDF's bookmarks (its table of contents), if it has any, to find the pages you need in a long PDF.\nNot for: the PDF's text (lean_pdf_read_text) or Word documents (lean_word_read_outline).\nHow: read it first, then read the pages you need."
    )]
    pub async fn pdf_read_outline(
        &self,
        Parameters(req): Parameters<PdfReadOutlineRequest>,
    ) -> String {
        offload(move || guarded(move || tools::pdf::pdf_read_outline(&req.path))).await
    }

    #[tool(
        name = "lean_analyze_workspace",
        description = "Use for: seeing which files and folders a folder holds before reading anything, or a file's details.\nNot for: reading what a file says (lean_file_read, lean_word_read_text, lean_pdf_read_text, lean_excel_inspect — group \"office\" for the last three) or searching inside files (lean_file_search).\nHow: pass `path`, or omit it for the chat's folder."
    )]
    pub async fn analyze_workspace(
        &self,
        Parameters(req): Parameters<AnalyzeWorkspaceRequest>,
    ) -> String {
        offload(move || {
            guarded(move || {
                tools::workspace::analyze_workspace(
                    req.path.as_deref().unwrap_or("."),
                    req.max_depth,
                )
            })
        })
        .await
    }

    #[tool(
        name = "lean_file_search",
        description = "Use for: finding where text appears across a folder's files (a function's definition and its callers, a setting, an error message): each match as path:line: text.\nNot for: reading a file (lean_file_read), searching one document a reader opened (lean_doc_search), or listing a folder (lean_analyze_workspace).\nHow: pass `pattern` and the folder as `path`; narrow with `glob` (*.py); set `regex` for a|b. Then read around a match with lean_file_read start_line/end_line."
    )]
    pub async fn file_search(&self, Parameters(req): Parameters<FileSearchRequest>) -> String {
        offload(move || {
            guarded(move || {
                tools::search::file_search(
                    &req.pattern,
                    req.path.as_deref(),
                    req.glob.as_deref(),
                    req.regex,
                    req.case_sensitive,
                    req.max_results,
                )
            })
        })
        .await
    }

    #[tool(
        name = "lean_file_read",
        description = "Use for: reading or inspecting a text file (code, Markdown, CSV rows, logs, JSON and the like) as numbered lines, a page at a time, or only the lines containing `query`.\nNot for: PDFs (lean_pdf_read_text), Word files (lean_word_read_text), spreadsheets (lean_excel_inspect + lean_excel_read_rows), images (lean_read_image), or summing/filtering CSV data with code (execute_math_python).\nHow: to find a definition or a setting, search first (`query` here, or lean_file_search across a folder) and read start_line/end_line around the match rather than whole files; one read serves at most 300 lines. Continue with lean_doc_read_chunk by the reply's document_id; the line numbers are the ones lean_file_replace_lines takes."
    )]
    pub async fn file_read(&self, Parameters(req): Parameters<FileReadRequest>) -> String {
        offload(move || {
            guarded(move || {
                tools::fs::file_read(
                    &req.path,
                    req.start_line,
                    req.end_line,
                    req.query.as_deref(),
                )
            })
        })
        .await
    }

    #[tool(
        name = "lean_read_image",
        description = "Use for: looking at an image file (png, jpg, gif, webp, bmp).\nNot for: text files (lean_file_read), or a model that cannot see images, which it does not help.\nHow: pass the image's `path`."
    )]
    pub async fn read_image(
        &self,
        Parameters(req): Parameters<ReadImageRequest>,
    ) -> CallToolResult {
        // Returns a CallToolResult (image content), not the String envelope the
        // text tools return: an image can only reach a vision model as an image
        // content block. The daemon preserves that block and injects it into the
        // conversation (see mcp/tools.rs::extract_images_from_rmcp).
        let outcome = crate::config::spawn_blocking(move || {
            catch_unwind(AssertUnwindSafe(|| tools::image::read_image(&req.path))).unwrap_or_else(
                |_| {
                    Err(error_response(
                        "INTERNAL_PANIC",
                        "An internal error occurred while reading the image.",
                        None,
                        Some("Retry; if this persists the file may be malformed."),
                    ))
                },
            )
        })
        .await;
        match outcome {
            Ok(Ok((data, mime, note))) => CallToolResult::success(vec![
                ContentBlock::text(note),
                ContentBlock::image(data, mime),
            ]),
            Ok(Err(envelope)) => CallToolResult::error(vec![ContentBlock::text(envelope)]),
            Err(_) => CallToolResult::error(vec![ContentBlock::text(error_response(
                "INTERNAL_ERROR",
                "The background task reading this image failed.",
                None,
                Some("Retry the request."),
            ))]),
        }
    }

    #[tool(
        name = "lean_file_write",
        description = "Use for: creating a text file, or replacing one entirely, with the content given; missing folders are created.\nNot for: changing part of a file (lean_file_replace_str or lean_file_replace_lines), Word or Excel files and the scripts that would build them (lean_word_write_doc, lean_excel_write: group \"office\"), or more than about 20,000 characters in one call.\nHow: write a longer file in parts, the first with this tool and each next one with lean_file_append. outputs/ holds only files the user asked for; notes, scratch files and scripts go in work/."
    )]
    pub async fn file_write(&self, Parameters(req): Parameters<FileWriteRequest>) -> String {
        offload(move || {
            guarded(move || {
                tools::fs::file_write(&req.path, &req.content, req.dry_run.unwrap_or(false))
            })
        })
        .await
    }

    #[tool(
        name = "lean_file_append",
        description = "Use for: adding text to the end of an existing text file: a running log, or the next part of a long file begun with lean_file_write.\nNot for: a file that does not exist yet (lean_file_write), or text that belongs in the middle of a file (lean_file_replace_str).\nHow: keep one call under about 20,000 characters, and continue with another append."
    )]
    pub async fn file_append(&self, Parameters(req): Parameters<FileAppendRequest>) -> String {
        offload(move || {
            guarded(move || {
                tools::fs::file_append(&req.path, &req.content, req.dry_run.unwrap_or(false))
            })
        })
        .await
    }

    #[tool(
        name = "lean_file_replace_str",
        description = "Use for: changing part of a text file by replacing exact text; the usual way to edit a file.\nNot for: rewriting most of a file (lean_file_write), or Word and Excel files (lean_word_write_doc, lean_excel_write — group \"office\").\nHow: old_str must match one place in the file (or pass replace_all to change every match); copy it exactly from what you read. The result shows the edited lines as they now read."
    )]
    pub async fn file_replace_str(
        &self,
        Parameters(req): Parameters<FileReplaceStrRequest>,
    ) -> String {
        offload(move || {
            guarded(move || {
                tools::fs::file_replace_str(
                    &req.path,
                    &req.old_str,
                    &req.new_str,
                    req.replace_all.unwrap_or(false),
                    req.dry_run.unwrap_or(false),
                )
            })
        })
        .await
    }

    #[tool(
        name = "lean_file_replace_lines",
        description = "Use for: replacing a range of lines in a text file with new text, when you know the line numbers.\nNot for: an edit you can describe by its text (lean_file_replace_str is safer), or Word and Excel files (lean_word_write_doc, lean_excel_write — group \"office\").\nHow: number lines as lean_file_read shows them. The result shows the new lines with their new numbers; use those for the next edit, not the old ones."
    )]
    pub async fn file_replace_lines(
        &self,
        Parameters(req): Parameters<FileReplaceLinesRequest>,
    ) -> String {
        offload(move || {
            guarded(move || {
                tools::fs::file_replace_lines(
                    &req.path,
                    req.start_line,
                    req.end_line,
                    &req.new_content,
                    req.dry_run.unwrap_or(false),
                )
            })
        })
        .await
    }

    #[tool(
        name = "lean_cache_list",
        description = "Use for: finding a file this chat downloaded with lean_web_scrape when its path is no longer at hand: each download's path, size and source URL.\nNot for: the chat's own files (lean_analyze_workspace), or reading a download (open its path with the reader for its type).\nHow: call it with no arguments. Downloads are removed after the chat has gone a day without use; scrape the URL again for a removed one."
    )]
    pub async fn cache_list(&self) -> String {
        offload(move || guarded(tools::cache::cache_list)).await
    }

    #[tool(
        name = "lean_cache_view",
        description = "Reads the text content of a file previously stored in the scratch cache directory."
    )]
    pub async fn cache_view(&self, Parameters(req): Parameters<CacheFilenameRequest>) -> String {
        offload(move || guarded(move || tools::cache::cache_view(&req.filename))).await
    }

    #[tool(
        name = "lean_cache_delete",
        description = "Deletes a single file from the scratch cache directory."
    )]
    pub async fn cache_delete(&self, Parameters(req): Parameters<CacheFilenameRequest>) -> String {
        offload(move || guarded(move || tools::cache::cache_delete(&req.filename))).await
    }

    #[tool(
        name = "lean_cache_clear",
        description = "Deletes files from the scratch cache directory and returns how many were removed. Files modified in the last 15 minutes are kept, since another task running at the same time may still be reading one."
    )]
    pub async fn cache_clear(&self) -> String {
        offload(move || guarded(tools::cache::cache_clear)).await
    }

    #[tool(
        name = "lean_scratchpad_set",
        description = "Stores a key/value pair in the persistent scratchpad for recall across turns."
    )]
    pub async fn scratchpad_set(
        &self,
        Parameters(req): Parameters<ScratchpadSetRequest>,
    ) -> String {
        offload(move || guarded(move || tools::scratchpad::scratchpad_set(&req.key, &req.value)))
            .await
    }

    #[tool(
        name = "lean_scratchpad_get",
        description = "Retrieves a previously stored scratchpad value by key."
    )]
    pub async fn scratchpad_get(
        &self,
        Parameters(req): Parameters<ScratchpadKeyRequest>,
    ) -> String {
        offload(move || guarded(move || tools::scratchpad::scratchpad_get(&req.key))).await
    }

    #[tool(
        name = "lean_scratchpad_delete",
        description = "Deletes a key from the persistent scratchpad."
    )]
    pub async fn scratchpad_delete(
        &self,
        Parameters(req): Parameters<ScratchpadKeyRequest>,
    ) -> String {
        offload(move || guarded(move || tools::scratchpad::scratchpad_delete(&req.key))).await
    }

    #[tool(
        name = "lean_scratchpad_list",
        description = "Lists all keys currently stored in the persistent scratchpad."
    )]
    pub async fn scratchpad_list(&self) -> String {
        offload(move || guarded(tools::scratchpad::scratchpad_list)).await
    }
}

// Separated from `core_tool_router` (rather than just `#[cfg]`-gating the
// method in place) so it can be dropped from the advertised tool set on
// Android via a plain runtime condition in `KittyToolsServer::new`, matching
// the viz router below — an app-sandbox shell backed by toybox isn't a
// useful `lean_shell` for a model to drive, and it's the tool with the
// widest blast radius against the daemon's path-containment check. Kept
// compiling on every target (see `tools::shell`'s non-Windows fallback) so
// this is a registration decision, not a build one.
#[tool_router(router = shell_tool_router)]
impl KittyToolsServer {
    // The description is replaced at start-up with one written for the
    // system (`tools::shell::description`); this one is its fallback.
    #[tool(
        name = "lean_shell",
        description = "Runs a command in the shell, in the chat's folder unless cwd says otherwise, and returns its output, cut short if long."
    )]
    pub async fn shell(&self, Parameters(req): Parameters<ShellRequest>) -> String {
        tools::shell::shell(
            &req.command,
            req.cwd.as_deref(),
            req.timeout_secs,
            req.dry_run.unwrap_or(false),
        )
        .await
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DocOpenRequest {
    /// Path to the document: PDF, Word (.docx), OpenDocument (.odt), PowerPoint (.pptx), Markdown or text.
    pub path: String,
    /// A section id from the map (such as "s3") to see its subsections in detail. Omit for the whole map.
    pub section: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DocFindRequest {
    /// The document id doc_open returned, or the file's path.
    pub document: String,
    /// Words to find. Put an exact phrase in double quotes. Optional when kind lists an index.
    pub query: Option<String>,
    /// Which index: text (default), terms, numbers, dates, names, tables, figures, footnotes, references, xrefs.
    pub kind: Option<String>,
    /// Most results to list (default 8 for text, 15 otherwise; at most 40).
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DocReadRequest {
    /// The document id doc_open returned, or the file's path.
    pub document: String,
    /// A section ("s2.1"), a run of sections ("s2-s5"), passages ("p12,p40" or "p12-p15"), or "next" to continue after the last read.
    pub target: String,
    /// Passages to add either side of each passage asked for (default 1; 0 for none). Not applied to sections.
    pub context: Option<u32>,
    /// Most tokens to return (default 3000, at most 8000).
    pub max_tokens: Option<u32>,
}

/// Its own router block, so the tools join only when the configuration asks
/// for them (`InProcessConfig::docindex_enabled`).
#[tool_router(router = doc_tool_router)]
impl KittyToolsServer {
    #[tool(
        name = "doc_open",
        description = "Use for: a long document (PDF, Word, OpenDocument, PowerPoint, Markdown, text, or a web page saved to a file): returns its map, the numbered sections with their size and key terms, and what is indexed (tables, numbers, dates, names, defined terms).\nNot for: code, JSON or CSV (lean_file_read), spreadsheets (lean_excel_inspect), or a page range you already know (lean_pdf_read_text).\nHow: open it once, then doc_find to locate something or doc_read to read a section, instead of reading the whole file."
    )]
    pub async fn doc_open(&self, Parameters(req): Parameters<DocOpenRequest>) -> String {
        offload(move || guarded(move || tools::docs::open(&req.path, req.section.as_deref()))).await
    }

    #[tool(
        name = "doc_find",
        description = "Use for: finding where something is in a document doc_open opened: passage ids, each with its section and a one-line snippet.\nNot for: reading (doc_read), or searching many files (lean_file_search).\nHow: give words or an exact \"phrase\"; it matches words, not meanings. `kind` picks an index instead of the text (numbers, dates, names, tables, terms...), and with no query lists it. Read the useful passages with doc_read."
    )]
    pub async fn doc_find(&self, Parameters(req): Parameters<DocFindRequest>) -> String {
        offload(move || {
            guarded(move || {
                tools::docs::find(
                    &req.document,
                    req.query.as_deref(),
                    req.kind.as_deref(),
                    req.limit,
                )
            })
        })
        .await
    }

    #[tool(
        name = "doc_read",
        description = "Use for: reading part of a document doc_open opened, by section or passage id. Each passage is labelled with its id, page and section, for citing.\nNot for: a file you have not opened (doc_open), or line numbers for an edit (lean_file_read).\nHow: ask for several passages or sections in one call. To read a whole document, read \"s1\", then \"next\" until it says the end."
    )]
    pub async fn doc_read(&self, Parameters(req): Parameters<DocReadRequest>) -> String {
        offload(move || {
            guarded(move || {
                tools::docs::read(&req.document, &req.target, req.context, req.max_tokens)
            })
        })
        .await
    }
}

#[tool_router(router = viz_tool_router)]
impl KittyToolsServer {
    #[tool(
        name = "generate_accessible_table",
        description = "Use for: showing a table inline in the chat (WCAG 2.2 AA compliant HTML) when the individual values matter: comparisons across more than two dimensions, or data a reader needs to read exactly.\nNot for: a file the user asked for (lean_excel_write or lean_word_write_doc), numbers whose shape is the point (generate_accessible_chart), or hand-built HTML/Python scripts.\nHow: every row must have exactly as many values as there are headers."
    )]
    pub fn generate_accessible_table(
        &self,
        Parameters(req): Parameters<AccessibleTableRequest>,
    ) -> String {
        guarded(move || {
            tools::viz::generate_accessible_table(
                &req.title,
                &req.headers,
                &req.rows,
                req.summary.as_deref(),
            )
        })
    }

    #[tool(
        name = "generate_accessible_svg",
        description = "Use for: simple structured processes, hierarchies or user journeys built from a `steps` list (when you do not already have Mermaid source), shown inline as an accessible SVG.\nNot for: numeric data (generate_accessible_chart, or generate_accessible_table for raw values), sequence/class/state/ER/gantt/mindmap/gitGraph/timeline/pie diagrams or existing Mermaid source (generate_accessible_mermaid), or raw SVG/Python drawing scripts.\nHow: pick diagram_type by the shape of your data (see its description); every node comes from `steps`, with no built-in content. Example: {\"diagram_type\":\"tree\",\"title\":\"Support escalation\",\"description\":\"How support tickets route from triage to specialist or billing.\",\"steps\":[{\"id\":\"a\",\"text\":\"Tier 1 triage\",\"type\":\"start\",\"next\":[\"b\",\"c\"]},{\"id\":\"b\",\"text\":\"Tier 2 specialist\",\"type\":\"process\",\"next\":[\"d\"]},{\"id\":\"c\",\"text\":\"Billing team\",\"type\":\"end\"},{\"id\":\"d\",\"text\":\"Tier 3 engineering\",\"type\":\"end\"}]}"
    )]
    pub fn generate_accessible_svg(
        &self,
        Parameters(req): Parameters<AccessibleSvgRequest>,
    ) -> String {
        guarded(move || {
            let diagram_type = req.diagram_type.to_model();
            let steps: Vec<viz_model::Step> = req
                .steps
                .into_iter()
                .map(VizStepParam::into_model)
                .collect();
            tools::viz::generate_accessible_svg(diagram_type, &req.title, &req.description, steps)
        })
    }

    #[tool(
        name = "generate_accessible_chart",
        description = "Use for: a bar or line chart shown in the chat, as an accessible SVG with a hidden data table for screen readers, when you have numbers per category and want to show comparison or trend.\nNot for: exact values (generate_accessible_table), steps or processes (generate_accessible_svg), matplotlib/Python chart scripts, or embedding a chart inside an Excel file (show the chart here in chat and put the numbers/formulas in the workbook with lean_excel_write).\nHow: every series needs one value per category. Example: {\"chart_type\":\"bar\",\"title\":\"Revenue by quarter\",\"description\":\"Revenue rose each quarter, with the largest jump in Q3.\",\"categories\":[\"Q1\",\"Q2\",\"Q3\",\"Q4\"],\"series\":[{\"name\":\"Revenue\",\"values\":[12.4,15.1,22.8,24.0]}],\"y_label\":\"USD millions\"}"
    )]
    pub fn generate_accessible_chart(
        &self,
        Parameters(req): Parameters<AccessibleChartRequest>,
    ) -> String {
        guarded(move || {
            let chart_type = req.chart_type.to_model();
            let series: Vec<viz_model::ChartSeries> = req
                .series
                .into_iter()
                .map(|s| viz_model::ChartSeries {
                    name: s.name,
                    values: s.values,
                })
                .collect();
            tools::viz::generate_accessible_chart(
                chart_type,
                &req.title,
                &req.description,
                req.categories,
                series,
                req.x_label.as_deref(),
                req.y_label.as_deref(),
            )
        })
    }

    #[tool(
        name = "generate_accessible_mermaid",
        description = "Use for: Mermaid diagrams shown in the chat — the default for sequence, class, state, ER, gantt, mindmap, gitGraph, timeline and pie diagrams, or whenever you already have Mermaid source (also supports flowcharts and journey maps).\nNot for: numeric bar/line charts (generate_accessible_chart), raw-value tables (generate_accessible_table), simple `steps`-based hierarchies/journeys without Mermaid source (generate_accessible_svg), or raw SVG/Python drawing scripts.\nHow: rendered server-side into a static SVG; invalid or unsupported source returns an error instead of a blank frame. Example: {\"title\":\"Token request\",\"description\":\"The client requests a token from the auth server and receives a JWT.\",\"mermaid\":\"sequenceDiagram\\n  Client->>Auth: POST /token\\n  Auth-->>Client: 200 JWT\"}"
    )]
    pub fn generate_accessible_mermaid(
        &self,
        Parameters(req): Parameters<AccessibleMermaidRequest>,
    ) -> String {
        guarded(move || {
            tools::viz::mermaid::generate_accessible_mermaid(
                &req.mermaid,
                &req.title,
                &req.description,
            )
        })
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for KittyToolsServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
    }

    /// The generated dispatch, run inside this server's configuration so the
    /// tools below it read the host's settings rather than the process
    /// environment.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ErrorData> {
        // The chat the engine filed this call under, out of the arguments
        // and into the call's configuration.
        let mut request = request;
        let config = self
            .config
            .for_chat(crate::config::take_chat(&mut request.arguments));
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        crate::config::scope(config, self.tool_router.call(tcc)).await
    }
}

#[cfg(test)]
mod tests {
    use crate::config::InProcessConfig;

    /// Two chats in one process: neither sees the other's scratchpad or
    /// downloads (`config::take_chat`, `InProcessConfig::chat_dir`).
    #[tokio::test]
    async fn two_chats_keep_their_own_scratchpad_and_downloads() {
        use crate::config::scope;
        use crate::tools::{cache, scratchpad};
        use std::sync::Arc;

        let home = std::env::temp_dir().join(format!("kt-chats-{}", std::process::id()));
        let base = Arc::new(InProcessConfig {
            plugin_home: Some(home.clone()),
            ..Default::default()
        });
        let a = base.for_chat(Some("chat-a".into()));
        let b = base.for_chat(Some("chat-b".into()));

        scope(a.clone(), async {
            scratchpad::scratchpad_set("plan", "chat a's notes")
        })
        .await;
        let in_b = scope(b.clone(), async { scratchpad::scratchpad_get("plan") }).await;
        assert!(!in_b.contains("chat a's notes"), "{in_b}");
        let in_a = scope(a.clone(), async { scratchpad::scratchpad_get("plan") }).await;
        assert!(in_a.contains("chat a's notes"), "{in_a}");

        let downloads = a.chat_dir().unwrap().join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::write(downloads.join("report.csv"), "x").unwrap();
        std::fs::write(
            a.chat_dir()
                .unwrap()
                .join(kitty_doc::envelope::DOWNLOAD_SOURCES_FILE),
            "{\"file\":\"report.csv\",\"url\":\"https://x.test/report.csv\",\"at\":1}\n",
        )
        .unwrap();
        let listed_a = scope(a, async { cache::cache_list() }).await;
        let listed_b = scope(b, async { cache::cache_list() }).await;
        assert!(listed_a.contains("report.csv"), "{listed_a}");
        assert!(!listed_b.contains("report.csv"), "{listed_b}");
        let entry = &serde_json::from_str::<serde_json::Value>(&listed_a).unwrap()["data"][0];
        assert_eq!(entry["url"], "https://x.test/report.csv");
        assert!(
            entry["path"].as_str().unwrap().ends_with("report.csv"),
            "{entry}"
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    /// Two servers in one process, configured differently, each advertise
    /// their own tool surface - the in-process case, where the environment
    /// cannot tell them apart. (Moved here from config.rs when the document
    /// library split out into kitty-doc.)
    #[test]
    fn servers_in_one_process_follow_their_own_config() {
        let with = super::KittyToolsServer::with_config(InProcessConfig {
            viz_enabled: true,
            ..Default::default()
        });
        let without = super::KittyToolsServer::with_config(InProcessConfig::default());
        assert!(!without
            .tool_names()
            .iter()
            .any(|n| n.starts_with("lean_scratchpad")));
        let scratch = super::KittyToolsServer::with_config(InProcessConfig {
            scratchpad_enabled: true,
            ..Default::default()
        });
        assert_eq!(
            scratch
                .tool_names()
                .iter()
                .filter(|n| n.starts_with("lean_scratchpad"))
                .count(),
            4
        );
        assert!(with
            .tool_names()
            .iter()
            .any(|n| n == "generate_accessible_chart"));
        assert!(!without
            .tool_names()
            .iter()
            .any(|n| n == "generate_accessible_chart"));
    }
}

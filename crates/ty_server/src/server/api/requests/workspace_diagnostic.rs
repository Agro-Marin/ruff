use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use lsp_server::RequestId;
use lsp_types::WorkspaceDiagnosticRequest;
use lsp_types::{
    FullDocumentDiagnosticReport, PreviousResultId, ProgressToken,
    UnchangedDocumentDiagnosticReport, Uri, WorkDoneProgressBegin, WorkspaceDiagnosticParams,
    WorkspaceDiagnosticReport, WorkspaceDiagnosticReportPartialResult,
    WorkspaceDocumentDiagnosticReport, WorkspaceFullDocumentDiagnosticReport,
    WorkspaceUnchangedDocumentDiagnosticReport,
};
use ruff_db::diagnostic::Diagnostic;
use ruff_db::files::File;
use ruff_db::source::source_text;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use serde_json::json;
use ty_ide::{Hint, hints};
use ty_project::{ProgressReporter, ProjectDatabase};

use crate::PositionEncoding;
use crate::capabilities::ResolvedClientCapabilities;
use crate::document::DocumentKey;
use crate::server::api::diagnostics::{
    Diagnostics, to_lsp_diagnostic, unnecessary_hints_to_lsp_diagnostics,
};
use crate::server::api::traits::{
    BackgroundRequestHandler, RequestHandler, RetriableRequestHandler,
};
use crate::server::lazy_work_done_progress::LazyWorkDoneProgress;
use crate::server::{Action, Result};
use crate::session::client::Client;
use crate::session::index::Index;
use crate::session::{GlobalSettings, SessionSnapshot, SuspendedWorkspaceDiagnosticRequest};
use crate::system::file_to_uri;

pub(crate) struct WorkspaceDiagnosticRequestHandler;

impl RequestHandler for WorkspaceDiagnosticRequestHandler {
    type RequestType = WorkspaceDiagnosticRequest;
}

impl WorkspaceDiagnosticRequestHandler {
    fn workspace_diagnostics(
        snapshot: &SessionSnapshot,
        client: &Client,
        params: WorkspaceDiagnosticParams,
    ) -> WorkspaceDiagnosticReportResult {
        if !snapshot.global_settings().diagnostic_mode().is_workspace() {
            tracing::debug!("Workspace diagnostics is disabled; returning empty report");
            return WorkspaceDiagnosticReportResult::Report(WorkspaceDiagnosticReport::default());
        }

        let writer = ResponseWriter::new(
            params.partial_result_params.partial_result_token,
            params.previous_result_ids,
            snapshot,
            client,
        );

        let work_done_progress = LazyWorkDoneProgress::new(
            client,
            params.work_done_progress_params.work_done_token,
            WorkDoneProgressBegin {
                title: "Checking".into(),
                cancellable: Some(false),
                message: None,
                percentage: Some(0),
            },
            snapshot.resolved_client_capabilities(),
        );
        let mut reporter = WorkspaceDiagnosticsProgressReporter::new(work_done_progress, writer);

        for db in snapshot.projects() {
            db.check_with_reporter(&mut reporter);
        }

        reporter.into_final_report()
    }
}

impl BackgroundRequestHandler for WorkspaceDiagnosticRequestHandler {
    fn run(
        snapshot: &SessionSnapshot,
        client: &Client,
        params: WorkspaceDiagnosticParams,
    ) -> Result<WorkspaceDiagnosticReport> {
        Ok(Self::workspace_diagnostics(snapshot, client, params).into_report())
    }

    fn handle_request(
        id: &RequestId,
        snapshot: SessionSnapshot,
        client: &Client,
        params: WorkspaceDiagnosticParams,
    ) {
        let result = Self::workspace_diagnostics(&snapshot, client, params.clone());

        if let WorkspaceDiagnosticReportResult::Report(WorkspaceDiagnosticReport { items }) =
            &result
        {
            let all_unchanged = items.iter().all(|item| {
                matches!(
                    item,
                    WorkspaceDocumentDiagnosticReport::WorkspaceUnchangedDocumentDiagnosticReport(
                        _
                    )
                )
            });

            if all_unchanged {
                tracing::debug!(
                    "Suspending workspace diagnostic request, all diagnostics are unchanged or the project has no diagnostics"
                );

                client.queue_action(Action::SuspendWorkspaceDiagnostics(Box::new(
                    SuspendedWorkspaceDiagnosticRequest {
                        id: id.clone(),
                        params: json!(&params),
                        revision: snapshot.revision(),
                    },
                )));

                return;
            }
        }

        client.respond(id, Ok(result.into_report()));
    }
}

impl RetriableRequestHandler for WorkspaceDiagnosticRequestHandler {
    fn salsa_cancellation_error() -> lsp_server::ResponseError {
        lsp_server::ResponseError {
            code: lsp_server::ErrorCode::ServerCancelled as i32,
            message: "server cancelled the request".to_owned(),
            data: Some(json!(lsp_types::DiagnosticServerCancellationData {
                retrigger_request: true,
            })),
        }
    }
}

struct WorkspaceDiagnosticsProgressReporter<'a> {
    work_done: LazyWorkDoneProgress,
    state: Mutex<ProgressReporterState<'a>>,
}

impl<'a> WorkspaceDiagnosticsProgressReporter<'a> {
    fn new(work_done: LazyWorkDoneProgress, response: ResponseWriter<'a>) -> Self {
        Self {
            state: Mutex::new(ProgressReporterState {
                total_files: 0,
                checked_files: 0,
                last_response_sent: Instant::now(),
                response,
            }),
            work_done,
        }
    }

    fn into_final_report(self) -> WorkspaceDiagnosticReportResult {
        let state = self.state.into_inner().unwrap();
        state.response.into_final_report()
    }
}

impl ProgressReporter for WorkspaceDiagnosticsProgressReporter<'_> {
    fn set_files(&mut self, files: usize) {
        let state = self.state.get_mut().unwrap();
        state.total_files += files;
        state.report_progress(&self.work_done);
    }

    fn report_checked_file(&self, db: &ProjectDatabase, file: File, diagnostics: &[Diagnostic]) {
        let unnecessary_hints = hints(db, file);

        let Ok(mut state) = self.state.lock() else {
            return;
        };

        state.checked_files += 1;

        if state.checked_files == state.total_files {
            state.report_progress(&self.work_done);
        } else if state.last_response_sent.elapsed() >= Duration::from_millis(50) {
            state.last_response_sent = Instant::now();

            state.report_progress(&self.work_done);
        }

        if !diagnostics.is_empty() || !unnecessary_hints.is_empty() {
            state
                .response
                .write_diagnostics_for_file(db, file, diagnostics, &unnecessary_hints);
        }

        state.response.maybe_flush();
    }

    fn report_diagnostics(&mut self, db: &ProjectDatabase, diagnostics: Vec<Diagnostic>) {
        let mut by_file: BTreeMap<File, Vec<Diagnostic>> = BTreeMap::new();

        for diagnostic in diagnostics {
            if let Some(file) = diagnostic.primary_span().map(|span| span.expect_ty_file()) {
                by_file.entry(file).or_default().push(diagnostic);
            } else {
                tracing::debug!(
                    "Ignoring diagnostic without a file: {diagnostic}",
                    diagnostic = diagnostic.headline_message()
                );
            }
        }

        let response = &mut self.state.get_mut().unwrap().response;

        for (file, diagnostics) in by_file {
            let unnecessary_hints = hints(db, file);
            response.write_diagnostics_for_file(db, file, &diagnostics, &unnecessary_hints);
        }
        response.maybe_flush();
    }
}

struct ProgressReporterState<'a> {
    total_files: usize,
    checked_files: usize,
    last_response_sent: Instant,
    response: ResponseWriter<'a>,
}

impl ProgressReporterState<'_> {
    fn report_progress(&self, work_done: &LazyWorkDoneProgress) {
        let checked = self.checked_files;
        let total = self.total_files;

        #[expect(clippy::cast_possible_truncation)]
        let percentage = (checked * 100)
            .checked_div(total)
            .map(|result| result as u32);

        work_done.report_progress(format!("{checked}/{total} files"), percentage);

        if checked == total {
            work_done.set_finish_message(format!("Checked {total} files"));
        }
    }
}

#[derive(Debug)]
struct ResponseWriter<'a> {
    mode: ReportingMode,
    index: &'a Index,
    position_encoding: PositionEncoding,
    client_capabilities: ResolvedClientCapabilities,
    previous_result_ids: FxHashMap<DocumentKey, (Uri, String)>,
    global_settings: &'a GlobalSettings,
}

impl<'a> ResponseWriter<'a> {
    fn new(
        partial_result_token: Option<ProgressToken>,
        previous_result_ids: Vec<PreviousResultId>,
        snapshot: &'a SessionSnapshot,
        client: &Client,
    ) -> Self {
        let index = snapshot.index();
        let position_encoding = snapshot.position_encoding();

        let mode = if let Some(token) = partial_result_token {
            ReportingMode::Streaming(Streaming {
                first: true,
                client: client.clone(),
                token,
                is_test: snapshot.in_test(),
                last_flush: Instant::now(),
                changed: Vec::new(),
                unchanged: Vec::with_capacity(previous_result_ids.len()),
            })
        } else {
            ReportingMode::Bulk(Vec::new())
        };

        let previous_result_ids = previous_result_ids
            .into_iter()
            .map(|prev| (DocumentKey::from_uri(&prev.uri), (prev.uri, prev.value)))
            .collect();

        Self {
            mode,
            index,
            position_encoding,
            client_capabilities: snapshot.resolved_client_capabilities(),
            previous_result_ids,
            global_settings: snapshot.global_settings(),
        }
    }

    fn write_diagnostics_for_file(
        &mut self,
        db: &ProjectDatabase,
        file: File,
        diagnostics: &[Diagnostic],
        unnecessary_hints: &[Hint],
    ) {
        let Some(uri) = file_to_uri(db, file) else {
            tracing::debug!("Failed to convert file path to URI at {}", file.path(db));
            return;
        };

        if source_text(db, file).is_notebook() {
            return;
        }

        let key = DocumentKey::from_uri(&uri);
        let version = self
            .index
            .open_document_handle(&uri)
            .map(|doc| doc.version())
            .ok();

        let diagnostics = diagnostics
            .iter()
            .filter(|diagnostic| self.global_settings.should_show_diagnostic(diagnostic));
        let Some(result_id) = Diagnostics::result_id_from_hash(
            db,
            diagnostics.clone(),
            unnecessary_hints,
            self.client_capabilities,
        ) else {
            return;
        };

        let previous_result_id = self.previous_result_ids.remove(&key).map(|(_uri, id)| id);

        let report = match previous_result_id {
            Some(previous_id) if result_id == previous_id => {
                WorkspaceDocumentDiagnosticReport::WorkspaceUnchangedDocumentDiagnosticReport(
                    WorkspaceUnchangedDocumentDiagnosticReport {
                        uri,
                        version,
                        unchanged_document_diagnostic_report: UnchangedDocumentDiagnosticReport {
                            result_id,
                        },
                    },
                )
            }
            _ => {
                let mut lsp_diagnostics = diagnostics
                    .map(|diagnostic| {
                        to_lsp_diagnostic(
                            db,
                            diagnostic,
                            self.position_encoding,
                            self.client_capabilities,
                        )
                        .1
                    })
                    .collect::<Vec<_>>();
                lsp_diagnostics.extend(unnecessary_hints_to_lsp_diagnostics(
                    db,
                    file,
                    self.position_encoding,
                    unnecessary_hints,
                ));

                WorkspaceDocumentDiagnosticReport::WorkspaceFullDocumentDiagnosticReport(
                    WorkspaceFullDocumentDiagnosticReport {
                        uri,
                        version,
                        full_document_diagnostic_report: FullDocumentDiagnosticReport {
                            result_id: Some(result_id),
                            items: lsp_diagnostics,
                        },
                    },
                )
            }
        };

        self.write_report(report);
    }

    fn write_report(&mut self, report: WorkspaceDocumentDiagnosticReport) {
        match &mut self.mode {
            ReportingMode::Streaming(streaming) => {
                streaming.write_report(report);
            }
            ReportingMode::Bulk(all) => {
                all.push(report);
            }
        }
    }

    fn maybe_flush(&mut self) {
        match &mut self.mode {
            ReportingMode::Streaming(streaming) => streaming.maybe_flush(),
            ReportingMode::Bulk(_) => {}
        }
    }

    fn into_final_report(mut self) -> WorkspaceDiagnosticReportResult {
        let mut items = Vec::new();

        #[expect(
            clippy::iter_over_hash_type,
            reason = "workspace diagnostic reports are independently identified by URI"
        )]
        for (key, (previous_uri, _)) in self.previous_result_ids {
            let version = self
                .index
                .document(&key)
                .ok()
                .map(crate::session::index::Document::version);

            let report = WorkspaceFullDocumentDiagnosticReport {
                uri: previous_uri,
                version,
                full_document_diagnostic_report: FullDocumentDiagnosticReport {
                    result_id: None,
                    items: vec![],
                },
            }
            .into();

            items.push(report);
        }

        match &mut self.mode {
            ReportingMode::Streaming(streaming) => {
                items.extend(
                    std::mem::take(&mut streaming.changed).into_iter().map(
                        WorkspaceDocumentDiagnosticReport::WorkspaceFullDocumentDiagnosticReport,
                    ),
                );
                items.extend(std::mem::take(&mut streaming.unchanged).into_iter().map(
                    WorkspaceDocumentDiagnosticReport::WorkspaceUnchangedDocumentDiagnosticReport,
                ));
            }
            ReportingMode::Bulk(all) => {
                all.extend(items);
                items = std::mem::take(all);
            }
        }

        self.mode.create_result(items)
    }
}

#[derive(Debug)]
enum ReportingMode {
    Streaming(Streaming),

    Bulk(Vec<WorkspaceDocumentDiagnosticReport>),
}

impl ReportingMode {
    fn create_result(
        &mut self,
        items: Vec<WorkspaceDocumentDiagnosticReport>,
    ) -> WorkspaceDiagnosticReportResult {
        match self {
            ReportingMode::Streaming(streaming) => streaming.create_result(items),
            ReportingMode::Bulk(..) => {
                WorkspaceDiagnosticReportResult::Report(WorkspaceDiagnosticReport { items })
            }
        }
    }
}

#[derive(Debug)]
struct Streaming {
    first: bool,
    client: Client,
    token: ProgressToken,
    last_flush: Instant,
    is_test: bool,
    changed: Vec<WorkspaceFullDocumentDiagnosticReport>,
    unchanged: Vec<WorkspaceUnchangedDocumentDiagnosticReport>,
}

#[derive(Deserialize, Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
enum WorkspaceDiagnosticReportResult {
    Report(WorkspaceDiagnosticReport),
    PartialReport(WorkspaceDiagnosticReportPartialResult),
}

impl WorkspaceDiagnosticReportResult {
    fn into_report(self) -> WorkspaceDiagnosticReport {
        match self {
            Self::Report(report) => report,
            Self::PartialReport(WorkspaceDiagnosticReportPartialResult { items }) => {
                WorkspaceDiagnosticReport { items }
            }
        }
    }
}

impl Streaming {
    fn write_report(&mut self, report: WorkspaceDocumentDiagnosticReport) {
        match report {
            WorkspaceDocumentDiagnosticReport::WorkspaceFullDocumentDiagnosticReport(full) => {
                self.changed.push(full);
            }
            WorkspaceDocumentDiagnosticReport::WorkspaceUnchangedDocumentDiagnosticReport(
                unchanged,
            ) => {
                self.unchanged.push(unchanged);
            }
        }
    }

    fn maybe_flush(&mut self) {
        if self.changed.is_empty() {
            return;
        }

        let should_flush = if self.is_test {
            self.changed.len() >= 2
        } else {
            self.last_flush.elapsed().as_millis() >= 50
        };
        if !should_flush {
            return;
        }

        let items = self
            .changed
            .drain(..)
            .map(WorkspaceDocumentDiagnosticReport::WorkspaceFullDocumentDiagnosticReport)
            .collect();

        let partial_result = match self.create_result(items) {
            WorkspaceDiagnosticReportResult::PartialReport(partial_report) => partial_report,
            WorkspaceDiagnosticReportResult::Report(WorkspaceDiagnosticReport { items }) => {
                WorkspaceDiagnosticReportPartialResult { items }
            }
        };
        self.client
            .send_partial_result::<WorkspaceDiagnosticRequest>(self.token.clone(), partial_result);
        self.last_flush = Instant::now();
    }

    fn create_result(
        &mut self,
        items: Vec<WorkspaceDocumentDiagnosticReport>,
    ) -> WorkspaceDiagnosticReportResult {
        if self.first {
            self.first = false;
            WorkspaceDiagnosticReportResult::Report(WorkspaceDiagnosticReport { items })
        } else {
            WorkspaceDiagnosticReportResult::PartialReport(WorkspaceDiagnosticReportPartialResult {
                items,
            })
        }
    }
}

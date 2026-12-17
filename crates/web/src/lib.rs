//! The local owner web interface: a loopback adapter over the kernel.
//!
//! It carries no policy. It parses a bounded HTTP request, proves the browser
//! through the same opaque session model the CLI uses, checks a CSRF token on
//! every authenticated form, builds a `KernelCommand` from form fields and maps
//! the kernel's result or error to a page and status. Validation, revisions,
//! authorization and state stay in the kernel and the store.

pub mod forms;
pub mod html;
pub mod http;
mod pages;

use std::net::TcpListener;
use std::sync::Arc;

use http::{Method, Request, Response};
use pad_domain::{COMMAND_VERSION, ExportFormat, KernelCommand, KernelError, new_id};
use pad_kernel::{ApplicationService, SessionAuthority};
use pad_store::{SESSION_LIFETIME_HOURS, SqliteStore, session_csrf_token};
use serde_json::{Value, json};

use crate::forms::{field, parse_form};
use crate::pages::ProjectPage;

const SESSION_COOKIE: &str = "pad_session";

/// The web adapter for one owner instance.
pub struct Web {
    store: Arc<SqliteStore>,
    port: u16,
}

struct Auth {
    token: String,
    principal_id: String,
}

impl Web {
    pub fn new(store: Arc<SqliteStore>, port: u16) -> Self {
        Self { store, port }
    }

    /// Serve one parsed request. Pure with respect to the socket, so the whole
    /// interface is exercised by tests without opening a port.
    pub fn handle(&self, request: &Request) -> Response {
        if let Err(response) = self.check_host(request) {
            return response;
        }
        if request.method == Method::Post
            && let Err(response) = self.check_origin(request)
        {
            return response;
        }
        let segments: Vec<&str> = request
            .path
            .trim_start_matches('/')
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect();
        match (request.method, segments.as_slice()) {
            (Method::Get, []) => self.home(request),
            (Method::Get, ["login"]) => self.login_page(),
            (Method::Post, ["login"]) => self.login(request),
            (Method::Get, ["setup"]) => self.setup_page(),
            (Method::Post, ["setup"]) => self.setup(request),
            (Method::Post, ["logout"]) => self.logout(request),
            (Method::Post, ["projects"]) => self.create_project(request),
            (Method::Get, ["projects", id]) => self.project_page(request, id),
            (Method::Post, ["projects", id, "update"]) => self.update_project(request, id),
            (Method::Post, ["projects", id, "transition"]) => self.transition_project(request, id),
            (Method::Post, ["projects", id, "tasks"]) => self.add_task(request, id),
            (Method::Post, ["projects", id, "tasks", task_id, "update"]) => {
                self.update_task(request, id, task_id)
            }
            (Method::Post, ["projects", id, "tasks", task_id, "transition"]) => {
                self.transition_task(request, id, task_id)
            }
            (Method::Post, ["projects", id, "decisions"]) => self.record_decision(request, id),
            (Method::Post, ["projects", id, "approval"]) => self.issue_approval(request, id),
            (Method::Post, ["projects", id, "delete"]) => self.delete_project(request, id),
            (Method::Get, ["projects", id, "export"]) => self.export_project(request, id),
            (Method::Get, _) => Response::html(404, pages::not_found()),
            _ => Response::html(405, pages::method_not_allowed()),
        }
    }

    /// Refuse a Host header that does not name this loopback listener.
    ///
    /// This is the DNS-rebinding guard: a page on another origin that resolves
    /// its own name to `127.0.0.1` still sends its own Host.
    fn check_host(&self, request: &Request) -> Result<(), Response> {
        let Some(host) = request.header("host") else {
            return Err(Response::html(
                400,
                pages::error("Bad request", "the Host header is missing"),
            ));
        };
        let host = host.trim().to_ascii_lowercase();
        if host == format!("127.0.0.1:{}", self.port) || host == format!("localhost:{}", self.port)
        {
            Ok(())
        } else {
            Err(Response::html(
                400,
                pages::error(
                    "Bad request",
                    "the Host header does not name this loopback listener",
                ),
            ))
        }
    }

    /// Refuse a cross-origin POST. A missing Origin is a non-browser client;
    /// browsers send it on cross-origin form submissions.
    fn check_origin(&self, request: &Request) -> Result<(), Response> {
        let Some(origin) = request.header("origin") else {
            return Ok(());
        };
        let origin = origin.trim().to_ascii_lowercase();
        if origin == format!("http://127.0.0.1:{}", self.port)
            || origin == format!("http://localhost:{}", self.port)
        {
            Ok(())
        } else {
            Err(Response::html(
                403,
                pages::forbidden(&format!(
                    "the Origin header ({origin}) does not name this listener (expected http://127.0.0.1:{} or http://localhost:{}); open the interface in a normal browser tab, not an embedded preview",
                    self.port, self.port
                )),
            ))
        }
    }

    fn cookie_header(token: &str, max_age: i64) -> String {
        format!("{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age}")
    }

    fn require(&self, request: &Request) -> Result<Auth, Response> {
        let token = request.cookie(SESSION_COOKIE).unwrap_or_default();
        if token.is_empty() {
            return Err(self.not_authenticated(request));
        }
        match self.store.authenticate(&token) {
            Ok(principal_id) => Ok(Auth {
                token,
                principal_id,
            }),
            Err(_) => Err(self.not_authenticated(request)),
        }
    }

    fn not_authenticated(&self, request: &Request) -> Response {
        if request.method == Method::Post {
            Response::html(401, pages::unauthenticated())
        } else {
            Response::redirect("/login")
        }
    }

    fn require_csrf(&self, auth: &Auth, form: &[(String, String)]) -> Result<(), Response> {
        let presented = field(form, "csrf").unwrap_or_default();
        if presented == session_csrf_token(&auth.token) {
            Ok(())
        } else {
            Err(Response::html(
                403,
                pages::forbidden("the form token is missing or stale; reload the page"),
            ))
        }
    }

    fn service(&self, token: &str) -> ApplicationService<Arc<SqliteStore>> {
        ApplicationService::authenticated(self.store.clone(), self.store.clone(), token)
    }

    fn kernel_error(&self, error: &KernelError) -> Response {
        match error {
            KernelError::Unauthenticated(_) => Response::html(401, pages::unauthenticated()),
            KernelError::Forbidden(detail) => Response::html(403, pages::forbidden(detail)),
            KernelError::RevisionConflict => Response::html(
                409,
                pages::conflict("The revision you edited is no longer current."),
            ),
            KernelError::IdempotencyConflict => Response::html(
                409,
                pages::conflict("This form was already used for a different change."),
            ),
            KernelError::InvalidEnvelope(detail)
            | KernelError::SchemaViolation(detail)
            | KernelError::UnsupportedVersion(detail)
            | KernelError::ArchiveRejected(detail) => Response::html(422, pages::invalid(detail)),
            KernelError::NotFound => Response::html(404, pages::not_found()),
            KernelError::StorageUnavailable(detail)
            | KernelError::DependencyUnavailable(detail) => {
                Response::html(503, pages::unavailable(detail))
            }
            KernelError::Internal(detail) => {
                Response::html(500, pages::error("Internal error", detail))
            }
        }
    }

    fn form(&self, request: &Request) -> Result<Vec<(String, String)>, Response> {
        parse_form(&request.body).map_err(|error| {
            Response::html(
                400,
                pages::error(
                    "Bad request",
                    &format!("the form is invalid: {}", error.message),
                ),
            )
        })
    }

    /// Authenticate the cookie, parse the form and check the token, in that
    /// order, so each failure has its own visible status.
    fn signed_form(&self, request: &Request) -> Result<(Auth, Vec<(String, String)>), Response> {
        let auth = self.require(request)?;
        let form = self.form(request)?;
        self.require_csrf(&auth, &form)?;
        Ok((auth, form))
    }

    fn login_page(&self) -> Response {
        match self.store.has_owner() {
            Ok(true) => Response::html(200, pages::login(None)),
            Ok(false) => Response::redirect("/setup"),
            Err(error) => self.kernel_error(&error),
        }
    }

    fn setup_page(&self) -> Response {
        match self.store.has_owner() {
            Ok(true) => Response::redirect("/login"),
            Ok(false) => Response::html(200, pages::setup(None)),
            Err(error) => self.kernel_error(&error),
        }
    }

    fn setup(&self, request: &Request) -> Response {
        match self.store.has_owner() {
            Ok(true) => {
                return Response::html(
                    403,
                    pages::forbidden("the owner already exists; sign in instead"),
                );
            }
            Err(error) => return self.kernel_error(&error),
            Ok(false) => {}
        }
        let form = match self.form(request) {
            Ok(form) => form,
            Err(response) => return response,
        };
        let passphrase = field(&form, "passphrase").unwrap_or_default();
        let confirm = field(&form, "confirm").unwrap_or_default();
        if passphrase != confirm {
            return Response::html(422, pages::setup(Some("the two passphrases do not match")));
        }
        match self.store.bootstrap_owner(passphrase) {
            Ok(_) => Response::redirect("/login"),
            Err(
                error
                @ (KernelError::StorageUnavailable(_) | KernelError::DependencyUnavailable(_)),
            ) => self.kernel_error(&error),
            Err(error) => Response::html(422, pages::setup(Some(&error.to_string()))),
        }
    }

    fn login(&self, request: &Request) -> Response {
        match self.store.has_owner() {
            Ok(true) => {}
            Ok(false) => return Response::redirect("/setup"),
            Err(error) => return self.kernel_error(&error),
        }
        let form = match self.form(request) {
            Ok(form) => form,
            Err(response) => return response,
        };
        let passphrase = field(&form, "passphrase").unwrap_or_default();
        match self.store.open_session(passphrase) {
            Ok(session) => Response::redirect("/").with_header(
                "set-cookie",
                Self::cookie_header(&session.token, SESSION_LIFETIME_HOURS * 3600),
            ),
            Err(KernelError::Unauthenticated(detail)) => {
                Response::html(401, pages::login(Some(&detail)))
            }
            Err(error) => self.kernel_error(&error),
        }
    }

    fn logout(&self, request: &Request) -> Response {
        let (auth, _) = match self.signed_form(request) {
            Ok(value) => value,
            Err(response) => return response,
        };
        if let Err(error) = self.store.close_session(&auth.token) {
            return self.kernel_error(&error);
        }
        Response::redirect("/login").with_header("set-cookie", Self::cookie_header("", 0))
    }

    fn home(&self, request: &Request) -> Response {
        let auth = match self.require(request) {
            Ok(auth) => auth,
            Err(response) => return response,
        };
        let command = command(
            &auth.principal_id,
            "project.list",
            None,
            None,
            json!({"limit": 50}),
            new_id("cmd"),
        );
        match self.service(&auth.token).execute(&command) {
            Ok(result) => {
                let projects = result.workflows.unwrap_or_default();
                let csrf = session_csrf_token(&auth.token);
                let notice = if query_value(request, "notice").as_deref() == Some("deleted") {
                    Some("Project deleted.")
                } else {
                    None
                };
                Response::html(200, pages::home(&projects, &csrf, &new_id("cmd"), notice))
            }
            Err(error) => self.kernel_error(&error),
        }
    }

    fn project_page(&self, request: &Request, workflow_id: &str) -> Response {
        let auth = match self.require(request) {
            Ok(auth) => auth,
            Err(response) => return response,
        };
        let command = command(
            &auth.principal_id,
            "project.get",
            Some(workflow_id),
            None,
            json!({}),
            new_id("cmd"),
        );
        match self.service(&auth.token).execute(&command) {
            Ok(result) => match result.state {
                Some(workflow) => {
                    let csrf = session_csrf_token(&auth.token);
                    let page_id = new_id("page");
                    Response::html(
                        200,
                        pages::project(
                            &workflow,
                            &ProjectPage {
                                csrf: &csrf,
                                page_id: &page_id,
                            },
                        ),
                    )
                }
                None => Response::html(500, pages::internal()),
            },
            Err(error) => self.kernel_error(&error),
        }
    }

    fn create_project(&self, request: &Request) -> Response {
        let (auth, form) = match self.signed_form(request) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let input = json!({
            "title": field(&form, "title").unwrap_or_default(),
            "objective": field(&form, "objective").unwrap_or_default(),
            "completion_criteria": criteria_from(field(&form, "criteria").unwrap_or_default()),
            "maximum_data_class": field(&form, "maximum_data_class").unwrap_or("D1"),
        });
        let command = command(
            &auth.principal_id,
            "project.create",
            None,
            None,
            input,
            command_id(&form),
        );
        match self.service(&auth.token).execute(&command) {
            Ok(result) => match result.workflow_id {
                Some(workflow_id) => Response::redirect(&format!("/projects/{workflow_id}")),
                None => Response::html(500, pages::internal()),
            },
            Err(error) => self.kernel_error(&error),
        }
    }

    fn update_project(&self, request: &Request, workflow_id: &str) -> Response {
        let (auth, form) = match self.signed_form(request) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let expected_revision = match revision(&form) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let changes = json!({
            "title": field(&form, "title").unwrap_or_default(),
            "objective": field(&form, "objective").unwrap_or_default(),
            "completion_criteria": criteria_from(field(&form, "criteria").unwrap_or_default()),
        });
        let command = command(
            &auth.principal_id,
            "project.update",
            Some(workflow_id),
            Some(expected_revision),
            json!({"changes": changes}),
            command_id(&form),
        );
        self.project_mutation(&auth, &command, workflow_id)
    }

    fn transition_project(&self, request: &Request, workflow_id: &str) -> Response {
        let (auth, form) = match self.signed_form(request) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let expected_revision = match revision(&form) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let operation = field(&form, "operation").unwrap_or_default().to_string();
        let input = if operation == "project.complete" {
            json!({
                "completion_note": field(&form, "completion_note").unwrap_or_default(),
                "completion_evidence": evidence_from(
                    field(&form, "evidence").unwrap_or_default()
                ),
            })
        } else {
            json!({"reason": field(&form, "reason").unwrap_or_default()})
        };
        let command = command(
            &auth.principal_id,
            &operation,
            Some(workflow_id),
            Some(expected_revision),
            input,
            command_id(&form),
        );
        self.project_mutation(&auth, &command, workflow_id)
    }

    fn add_task(&self, request: &Request, workflow_id: &str) -> Response {
        let (auth, form) = match self.signed_form(request) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let expected_revision = match revision(&form) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let mut input = json!({
            "title": field(&form, "title").unwrap_or_default(),
            "priority": field(&form, "priority").unwrap_or("normal"),
            "dependency_ids": ids_from(field(&form, "dependency_ids").unwrap_or_default()),
        });
        if let Some(description) = field(&form, "description").filter(|value| !value.is_empty()) {
            input["description"] = json!(description);
        }
        if let Some(due_at) = field(&form, "due_at").filter(|value| !value.trim().is_empty()) {
            input["due_at"] = json!(due_at.trim());
        }
        let command = command(
            &auth.principal_id,
            "task.add",
            Some(workflow_id),
            Some(expected_revision),
            input,
            command_id(&form),
        );
        self.project_mutation(&auth, &command, workflow_id)
    }

    fn update_task(&self, request: &Request, workflow_id: &str, task_id: &str) -> Response {
        let (auth, form) = match self.signed_form(request) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let expected_revision = match revision(&form) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let mut changes = json!({
            "title": field(&form, "title").unwrap_or_default(),
            "description": field(&form, "description").unwrap_or_default(),
            "priority": field(&form, "priority").unwrap_or("normal"),
            "dependency_ids": ids_from(field(&form, "dependency_ids").unwrap_or_default()),
        });
        if let Some(due_at) = field(&form, "due_at").filter(|value| !value.trim().is_empty()) {
            changes["due_at"] = json!(due_at.trim());
        }
        let input = json!({"task_id": task_id, "changes": changes});
        let command = command(
            &auth.principal_id,
            "task.update",
            Some(workflow_id),
            Some(expected_revision),
            input,
            command_id(&form),
        );
        self.project_mutation(&auth, &command, workflow_id)
    }

    fn transition_task(&self, request: &Request, workflow_id: &str, task_id: &str) -> Response {
        let (auth, form) = match self.signed_form(request) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let expected_revision = match revision(&form) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let operation = field(&form, "operation").unwrap_or_default().to_string();
        let reason = field(&form, "reason").unwrap_or_default();
        let input = if operation == "task.complete" || operation == "task.cancel" {
            json!({
                "task_id": task_id,
                "completion_note": field(&form, "completion_note").unwrap_or_default(),
                "reason": reason,
            })
        } else {
            json!({"task_id": task_id, "reason": reason})
        };
        let command = command(
            &auth.principal_id,
            &operation,
            Some(workflow_id),
            Some(expected_revision),
            input,
            command_id(&form),
        );
        self.project_mutation(&auth, &command, workflow_id)
    }

    fn record_decision(&self, request: &Request, workflow_id: &str) -> Response {
        let (auth, form) = match self.signed_form(request) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let expected_revision = match revision(&form) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let input = json!({"content": field(&form, "content").unwrap_or_default()});
        let command = command(
            &auth.principal_id,
            "decision.record",
            Some(workflow_id),
            Some(expected_revision),
            input,
            command_id(&form),
        );
        self.project_mutation(&auth, &command, workflow_id)
    }

    fn issue_approval(&self, request: &Request, workflow_id: &str) -> Response {
        let (auth, form) = match self.signed_form(request) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let expected_revision = match revision(&form) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let command = command(
            &auth.principal_id,
            "approval.issue",
            Some(workflow_id),
            Some(expected_revision),
            json!({}),
            command_id(&form),
        );
        match self.service(&auth.token).execute(&command) {
            Ok(result) => match result.approval {
                Some(approval) => {
                    let csrf = session_csrf_token(&auth.token);
                    let page_id = new_id("page");
                    Response::html(
                        200,
                        pages::approval(workflow_id, &approval, expected_revision, &csrf, &page_id),
                    )
                }
                None => Response::html(500, pages::internal()),
            },
            Err(error) => self.kernel_error(&error),
        }
    }

    fn delete_project(&self, request: &Request, workflow_id: &str) -> Response {
        let (auth, form) = match self.signed_form(request) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let expected_revision = match revision(&form) {
            Ok(value) => value,
            Err(response) => return response,
        };
        let input = json!({
            "confirmation_id": field(&form, "confirmation_id").unwrap_or_default(),
        });
        let command = command(
            &auth.principal_id,
            "project.delete",
            Some(workflow_id),
            Some(expected_revision),
            input,
            command_id(&form),
        );
        match self.service(&auth.token).execute(&command) {
            Ok(_) => Response::redirect("/?notice=deleted"),
            Err(error) => self.kernel_error(&error),
        }
    }

    fn export_project(&self, request: &Request, workflow_id: &str) -> Response {
        let auth = match self.require(request) {
            Ok(auth) => auth,
            Err(response) => return response,
        };
        let format = query_value(request, "format").unwrap_or_default();
        let command = command(
            &auth.principal_id,
            "project.export",
            Some(workflow_id),
            None,
            json!({"format": format}),
            new_id("cmd"),
        );
        match self.service(&auth.token).execute(&command) {
            Ok(result) => match result.export {
                Some(document) => {
                    let label = match document.format {
                        ExportFormat::Markdown => "markdown",
                        ExportFormat::Json => "json",
                    };
                    let csrf = session_csrf_token(&auth.token);
                    Response::html(
                        200,
                        pages::export(workflow_id, label, &document.content, &csrf),
                    )
                }
                None => Response::html(500, pages::internal()),
            },
            Err(error) => self.kernel_error(&error),
        }
    }

    fn project_mutation(
        &self,
        auth: &Auth,
        command: &KernelCommand,
        workflow_id: &str,
    ) -> Response {
        match self.service(&auth.token).execute(command) {
            Ok(_) => Response::redirect(&format!("/projects/{workflow_id}")),
            Err(error) => self.kernel_error(&error),
        }
    }
}

fn query_value(request: &Request, name: &str) -> Option<String> {
    parse_form(request.query.as_bytes())
        .ok()
        .and_then(|fields| field(&fields, name).map(str::to_string))
}

fn revision(form: &[(String, String)]) -> Result<i64, Response> {
    field(form, "expected_revision")
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| {
            Response::html(
                422,
                pages::invalid("expected_revision is missing or not a number"),
            )
        })
}

/// Build the one command envelope shape the kernel accepts.
#[allow(clippy::too_many_arguments)]
fn command(
    principal_id: &str,
    operation: &str,
    workflow_id: Option<&str>,
    expected_revision: Option<i64>,
    input: Value,
    command_id: String,
) -> KernelCommand {
    KernelCommand {
        command_version: COMMAND_VERSION.to_string(),
        command_id,
        request_id: new_id("req"),
        principal_id: principal_id.to_string(),
        operation: operation.to_string(),
        workflow_id: workflow_id.map(str::to_string),
        expected_revision,
        origin: None,
        input,
        source_refs: Vec::new(),
        trace_id: new_id("trace"),
        extensions: None,
    }
}

fn criteria_from(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn ids_from(text: &str) -> Vec<String> {
    text.split(|character: char| character == ',' || character.is_whitespace())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

/// Turn `index: ref, ref` lines into the evidence array the kernel validates.
/// A malformed line becomes an entry the schema rejects instead of being
/// silently dropped.
fn evidence_from(text: &str) -> Value {
    let entries = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (index, rest) = line.split_once(':').unwrap_or((line, ""));
            let criterion_index = index.trim().parse::<i64>().unwrap_or(-1);
            let source_refs = ids_from(rest);
            json!({
                "criterion_index": criterion_index,
                "source_refs": source_refs,
            })
        })
        .collect::<Vec<_>>();
    json!(entries)
}

fn command_id(form: &[(String, String)]) -> String {
    field(form, "command_id")
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| new_id("cmd"))
}

/// Accept connections forever, one at a time.
///
/// One owner, one writer: serial handling keeps SQLite out of contention and
/// makes the order of browser actions easy to reason about. Each connection is
/// closed after one response.
pub fn serve(listener: TcpListener, web: Web) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else {
            continue;
        };
        let response = match http::read_request(&mut stream) {
            Ok(request) => web.handle(&request),
            Err(error) => {
                let heading = if error.status == 413 {
                    "Request too large"
                } else {
                    "Bad request"
                };
                Response::html(error.status, pages::error(heading, error.message))
            }
        };
        let _ = http::write_response(&mut stream, &response);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn web() -> Web {
        Web::new(
            Arc::new(SqliteStore::open_in_memory().expect("store")),
            8787,
        )
    }

    fn get(target: &str) -> Request {
        request(Method::Get, target, &[], Vec::new())
    }

    fn request(method: Method, target: &str, headers: &[(&str, &str)], body: Vec<u8>) -> Request {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        Request {
            method,
            path: path.to_string(),
            query: query.to_string(),
            headers: headers
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            body,
        }
    }

    #[test]
    fn a_foreign_host_is_refused_on_every_route() {
        let response = web().handle(&request(
            Method::Get,
            "/",
            &[("host", "evil.example:8787")],
            Vec::new(),
        ));
        assert_eq!(response.status, 400);
        assert!(response.body.contains("loopback"));

        let missing = web().handle(&get("/"));
        assert_eq!(missing.status, 400);
    }

    #[test]
    fn both_loopback_names_are_accepted() {
        let web = web();
        web.store
            .bootstrap_owner("correct horse battery staple")
            .expect("bootstrap");
        for host in ["127.0.0.1:8787", "localhost:8787", "LOCALHOST:8787"] {
            let response = web.handle(&request(
                Method::Get,
                "/login",
                &[("host", host)],
                Vec::new(),
            ));
            assert_eq!(response.status, 200, "host {host}");
        }
    }

    #[test]
    fn a_cross_origin_post_is_refused() {
        let response = web().handle(&request(
            Method::Post,
            "/login",
            &[
                ("host", "127.0.0.1:8787"),
                ("origin", "http://evil.example/\"<script>"),
            ],
            b"passphrase=x".to_vec(),
        ));
        assert_eq!(response.status, 403);
        assert!(response.body.contains("does not name this listener"));
        assert!(
            response.body.contains("normal browser tab"),
            "the refusal points a browser preview at a normal tab"
        );
        assert!(!response.body.contains("<script>"));
        assert!(response.body.contains("&lt;script&gt;"));
    }

    #[test]
    fn an_opaque_null_origin_is_refused_with_guidance() {
        let response = web().handle(&request(
            Method::Post,
            "/login",
            &[("host", "127.0.0.1:8787"), ("origin", "null")],
            b"passphrase=x".to_vec(),
        ));
        assert_eq!(response.status, 403);
        assert!(response.body.contains("Origin header (null)"));
        assert!(response.body.contains("expected http://127.0.0.1:8787"));
        assert!(response.body.contains("normal browser tab"));
    }

    #[test]
    fn each_kernel_failure_maps_to_a_distinct_status() {
        let web = web();
        let cases = [
            (KernelError::Unauthenticated("x".into()), 401),
            (KernelError::Forbidden("x".into()), 403),
            (KernelError::RevisionConflict, 409),
            (KernelError::IdempotencyConflict, 409),
            (KernelError::SchemaViolation("x".into()), 422),
            (KernelError::InvalidEnvelope("x".into()), 422),
            (KernelError::UnsupportedVersion("x".into()), 422),
            (KernelError::NotFound, 404),
            (KernelError::StorageUnavailable("x".into()), 503),
            (KernelError::DependencyUnavailable("x".into()), 503),
            (KernelError::Internal("x".into()), 500),
        ];
        for (error, expected) in cases {
            assert_eq!(web.kernel_error(&error).status, expected, "{error:?}");
        }
    }

    #[test]
    fn with_no_owner_login_redirects_to_setup_and_setup_offers_the_form() {
        let web = web();
        let login = web.handle(&request(
            Method::Get,
            "/login",
            &[("host", "127.0.0.1:8787")],
            Vec::new(),
        ));
        assert_eq!(login.status, 303);
        assert_eq!(
            login
                .headers
                .iter()
                .find(|(k, _)| k == "location")
                .map(|(_, v)| v.as_str()),
            Some("/setup")
        );
        let setup = web.handle(&request(
            Method::Get,
            "/setup",
            &[("host", "127.0.0.1:8787")],
            Vec::new(),
        ));
        assert_eq!(setup.status, 200);
        assert!(setup.body.contains("First run"));
    }
}

//! Server-rendered pages. Pure functions of already-fetched state.
//!
//! Every dynamic value is escaped. Pages carry no policy: they display what the
//! kernel returned, link to the actions the kernel defines, and post forms back
//! to the adapter. A button that names an action the current state cannot take
//! is still allowed to reach the kernel; the kernel refuses it.

use crate::html::escape;
use pad_domain::{Approval, DataClass, ProjectStatus, TaskPriority, TaskStatus, Workflow};

const STYLE: &str = "
body{font:16px/1.55 system-ui,sans-serif;max-width:58rem;margin:2.5rem auto;padding:0 1.25rem;color:#1b1b1b;background:#fbfbf9}
a{color:#0b5cad}
header{display:flex;justify-content:space-between;align-items:baseline;gap:1rem;border-bottom:1px solid #ddd;padding-bottom:.75rem;margin-bottom:1.5rem}
h1{font-size:1.6rem;margin:0}
h2{font-size:1.2rem;margin:1.5rem 0 .75rem}
h3{font-size:1rem;margin:1rem 0 .4rem}
form{margin:0}
label{display:block;margin:.6rem 0;font-weight:600}
input[type=password],input[type=text],textarea,select{display:block;width:100%;box-sizing:border-box;margin-top:.3rem;padding:.5rem;font:inherit;border:1px solid #bbb;border-radius:4px;background:#fff}
textarea{resize:vertical}
button{margin-top:.8rem;margin-right:.4rem;padding:.5rem 1rem;font:inherit;border:1px solid #0b5cad;border-radius:4px;background:#0b5cad;color:#fff;cursor:pointer}
button.secondary{background:#fff;color:#0b5cad}
button.danger{background:#9b1c1c;border-color:#9b1c1c}
ul.plain{list-style:none;padding:0}
li.project{padding:.6rem 0;border-bottom:1px solid #eee}
.task{border:1px solid #e5e5e0;border-radius:6px;padding:.8rem 1rem;margin:.8rem 0;background:#fff}
.task p{margin:.3rem 0}
details{margin:.5rem 0}
summary{cursor:pointer;color:#0b5cad}
.muted{color:#666}
.badge{display:inline-block;padding:.1rem .5rem;border:1px solid #bbb;border-radius:999px;font-size:.8rem;text-transform:uppercase;letter-spacing:.03em}
.notice{background:#eef6ee;border:1px solid #b7d7b7;padding:.6rem .8rem;border-radius:4px;margin-bottom:1rem}
.error{background:#fdeeee;border:1px solid #e0b4b4;padding:.8rem;border-radius:4px}
pre.text{white-space:pre-wrap;font:inherit;margin:.4rem 0}
pre.export{white-space:pre-wrap;font:13px/1.5 ui-monospace,monospace;background:#fff;border:1px solid #ddd;border-radius:4px;padding:1rem}
table{width:100%;border-collapse:collapse;margin:.5rem 0}
th,td{text-align:left;padding:.4rem .5rem;border-bottom:1px solid #eee;font-size:.95rem}
footer{margin-top:2rem;color:#777;font-size:.85rem}
";

fn layout(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title} — pad</title><style>{STYLE}</style></head>\
         <body>{body}<footer>Local owner interface. Loopback only.</footer></body></html>"
    )
}

fn shell(title: &str, body: &str) -> String {
    layout(&escape(title), body)
}

fn banner(message: Option<&str>, class: &str) -> String {
    message.map_or_else(String::new, |text| {
        format!("<div class=\"{class}\">{}</div>", escape(text))
    })
}

fn hidden(name: &str, value: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
        escape(name),
        escape(value)
    )
}

fn csrf_and_command(csrf: &str, command_id: &str) -> String {
    format!(
        "{}{}",
        hidden("csrf", csrf),
        hidden("command_id", command_id)
    )
}

fn page_command(page_id: &str, suffix: &str) -> String {
    format!("cmd-{page_id}-{suffix}")
}

pub fn login(error: Option<&str>) -> String {
    let notice = banner(error, "error");
    shell(
        "Sign in",
        &format!(
            "<h1>Sign in</h1>{notice}\
             <form method=\"post\" action=\"/login\">\
             <label>Owner passphrase\
             <input type=\"password\" name=\"passphrase\" required autofocus \
             autocomplete=\"current-password\"></label>\
             <button>Open session</button></form>"
        ),
    )
}

pub fn setup(error: Option<&str>) -> String {
    let notice = banner(error, "error");
    shell(
        "First run",
        &format!(
            "<h1>First run</h1>\
             <p>Create the single owner. The passphrase must be at least 15 \
             characters and is stored only as an Argon2id hash.</p>{notice}\
             <form method=\"post\" action=\"/setup\">\
             <label>Owner passphrase\
             <input type=\"password\" name=\"passphrase\" required autofocus \
             minlength=\"15\" autocomplete=\"new-password\"></label>\
             <label>Repeat the passphrase\
             <input type=\"password\" name=\"confirm\" required \
             minlength=\"15\" autocomplete=\"new-password\"></label>\
             <button>Create the owner</button></form>"
        ),
    )
}

pub fn home(projects: &[Workflow], csrf: &str, command_id: &str, notice: Option<&str>) -> String {
    let mut list = String::from("<p class=\"muted\">No projects yet.</p>");
    if !projects.is_empty() {
        let items = projects
            .iter()
            .map(|project| {
                format!(
                    "<li class=\"project\"><a href=\"/projects/{id}\">{title}</a> \
                     <span class=\"badge\">{status}</span> \
                     <span class=\"muted\">revision {revision} · updated {updated}</span></li>",
                    id = escape(&project.workflow_id),
                    title = escape(&project.title),
                    status = project_status(project.status),
                    revision = project.revision,
                    updated = escape(&project.updated_at),
                )
            })
            .collect::<String>();
        list = format!("<ul class=\"plain\">{items}</ul>");
    }
    shell(
        "Projects",
        &format!(
            "<header><h1>Projects</h1>{logout}</header>{notice}{list}\
             <section><h2>New project</h2>{create}</section>",
            logout = logout_form(csrf),
            notice = banner(notice, "notice"),
            create = create_form(csrf, command_id),
        ),
    )
}

fn logout_form(csrf: &str) -> String {
    format!(
        "<form method=\"post\" action=\"/logout\">{}<button class=\"secondary\">Sign out</button></form>",
        hidden("csrf", csrf)
    )
}

fn create_form(csrf: &str, command_id: &str) -> String {
    format!(
        "<form method=\"post\" action=\"/projects\">\
         {hidden}<label>Title<input type=\"text\" name=\"title\" maxlength=\"512\" required></label>\
         <label>Objective<textarea name=\"objective\" rows=\"3\" maxlength=\"10000\"></textarea></label>\
         <label>Completion criteria, one per line\
         <textarea name=\"criteria\" rows=\"3\"></textarea></label>\
         <label>Maximum data class<select name=\"maximum_data_class\">\
         <option value=\"D0\">D0 — public</option>\
         <option value=\"D1\" selected>D1 — personal</option>\
         <option value=\"D2\">D2 — private</option>\
         <option value=\"D3\">D3 — never to a model</option>\
         </select></label>\
         <button>Create project</button></form>",
        hidden = csrf_and_command(csrf, command_id),
    )
}

/// One rendered project page, with a fresh page nonce that namespaces every
/// form's command id so a refresh never collides with an earlier submission.
pub struct ProjectPage<'a> {
    pub csrf: &'a str,
    pub page_id: &'a str,
}

pub fn project(workflow: &Workflow, page: &ProjectPage<'_>) -> String {
    let criteria = if workflow.completion_criteria.is_empty() {
        "<p class=\"muted\">No completion criteria.</p>".to_string()
    } else {
        let items = workflow
            .completion_criteria
            .iter()
            .enumerate()
            .map(|(index, criterion)| {
                format!(
                    "<li><span class=\"muted\">[{index}]</span> {}</li>",
                    escape(criterion)
                )
            })
            .collect::<String>();
        format!("<ul>{items}</ul>")
    };
    let tasks = if workflow.tasks.is_empty() {
        "<p class=\"muted\">No tasks.</p>".to_string()
    } else {
        workflow
            .tasks
            .iter()
            .map(|task| task_block(workflow, task, page))
            .collect::<String>()
    };
    let decisions = if workflow.decisions.is_empty() {
        String::from("<p class=\"muted\">No decisions recorded.</p>")
    } else {
        let items = workflow
            .decisions
            .iter()
            .map(|decision| {
                format!(
                    "<li>{} <span class=\"muted\">{}</span></li>",
                    escape(&decision.content),
                    escape(&decision.created_at)
                )
            })
            .collect::<String>();
        format!("<ul>{items}</ul>")
    };
    shell(
        &workflow.title,
        &format!(
            "<header><h1>{title}</h1>{logout}</header>\
             <p><span class=\"badge\">{status}</span> \
             <span class=\"badge\">{data_class}</span> \
             <span class=\"muted\">revision {revision} · updated {updated}</span></p>\
             <p><a href=\"/projects/{id}/export?format=markdown\">Export Markdown</a> · \
             <a href=\"/projects/{id}/export?format=json\">Export JSON</a></p>\
             <h2>Objective</h2><pre class=\"text\">{objective}</pre>\
             <h2>Completion criteria</h2>{criteria}\
             <h2>Tasks</h2>{tasks}{add_task}\
             <h2>Project status</h2>{transition}\
             <h2>Decisions</h2>{decisions}{decision}\
             <h2>Edit project</h2>{update}\
             <h2>Delete project</h2>{approval}\
             <p><a href=\"/\">Back to projects</a></p>",
            title = escape(&workflow.title),
            logout = logout_form(page.csrf),
            status = project_status(workflow.status),
            data_class = data_class(workflow.maximum_data_class),
            revision = workflow.revision,
            updated = escape(&workflow.updated_at),
            id = escape(&workflow.workflow_id),
            objective = escape(&workflow.objective),
            criteria = criteria,
            tasks = tasks,
            add_task = add_task_form(workflow, page),
            transition = transition_form(workflow, page),
            decisions = decisions,
            decision = decision_form(workflow, page),
            update = update_form(workflow, page),
            approval = approval_form(workflow, page),
        ),
    )
}

fn task_block(workflow: &Workflow, task: &pad_domain::Task, page: &ProjectPage<'_>) -> String {
    let description = task
        .description
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map_or_else(String::new, |value| {
            format!("<p class=\"muted\">{}</p>", escape(value))
        });
    let dependencies = if task.dependency_ids.is_empty() {
        String::new()
    } else {
        format!(
            "<p class=\"muted\">Depends on: {}</p>",
            escape(&task.dependency_ids.join(", "))
        )
    };
    let due = task.due_at.as_deref().map_or_else(String::new, |value| {
        format!("<p class=\"muted\">Due: {}</p>", escape(value))
    });
    let task_id = escape(&task.task_id);
    format!(
        "<div class=\"task\" id=\"task-{task_id}\">\
         <p><strong>{title}</strong> <span class=\"badge\">{status}</span> \
         <span class=\"muted\">{priority} · revision {revision}</span></p>\
         {description}{dependencies}{due}\
         <details><summary>Edit task</summary>{edit}</details>\
         {transition}\
         </div>",
        task_id = task_id,
        title = escape(&task.title),
        status = task_status(task.status),
        priority = task_priority(task.priority),
        revision = task.revision,
        edit = update_task_form(workflow, task, page),
        transition = task_transition_form(workflow, task, page),
    )
}

fn add_task_form(workflow: &Workflow, page: &ProjectPage<'_>) -> String {
    format!(
        "<details><summary>Add a task</summary>\
         <form method=\"post\" action=\"/projects/{id}/tasks\">\
         {hidden}{rev}\
         <label>Title<input type=\"text\" name=\"title\" maxlength=\"512\" required></label>\
         <label>Description<textarea name=\"description\" rows=\"2\" maxlength=\"10000\"></textarea></label>\
         <label>Priority<select name=\"priority\">\
         <option value=\"low\">low</option>\
         <option value=\"normal\" selected>normal</option>\
         <option value=\"high\">high</option>\
         <option value=\"urgent\">urgent</option>\
         </select></label>\
         <label>Dependency task ids, separated by commas or new lines\
         <textarea name=\"dependency_ids\" rows=\"2\"></textarea></label>\
         <label>Due at, RFC 3339 UTC (optional)\
         <input type=\"text\" name=\"due_at\" maxlength=\"64\"></label>\
         <button>Add task</button></form></details>",
        id = escape(&workflow.workflow_id),
        hidden = csrf_and_command(page.csrf, &page_command(page.page_id, "task-add")),
        rev = hidden("expected_revision", &workflow.revision.to_string()),
    )
}

fn update_task_form(
    workflow: &Workflow,
    task: &pad_domain::Task,
    page: &ProjectPage<'_>,
) -> String {
    format!(
        "<form method=\"post\" action=\"/projects/{workflow_id}/tasks/{task_id}/update\">\
         {hidden}{rev}\
         <label>Title<input type=\"text\" name=\"title\" maxlength=\"512\" required value=\"{title}\"></label>\
         <label>Description<textarea name=\"description\" rows=\"2\" maxlength=\"10000\">{description}</textarea></label>\
         <label>Priority<select name=\"priority\">{priority_options}</select></label>\
         <label>Dependency task ids, separated by commas or new lines\
         <textarea name=\"dependency_ids\" rows=\"2\">{dependencies}</textarea></label>\
         <label>Due at, RFC 3339 UTC (optional)\
         <input type=\"text\" name=\"due_at\" maxlength=\"64\" value=\"{due_at}\"></label>\
         <button>Save task</button></form>",
        workflow_id = escape(&workflow.workflow_id),
        task_id = escape(&task.task_id),
        hidden = csrf_and_command(
            page.csrf,
            &page_command(page.page_id, &format!("task-edit-{}", task.task_id))
        ),
        rev = hidden("expected_revision", &workflow.revision.to_string()),
        title = escape(&task.title),
        description = escape(task.description.as_deref().unwrap_or("")),
        priority_options = priority_options(task.priority),
        dependencies = escape(&task.dependency_ids.join("\n")),
        due_at = escape(task.due_at.as_deref().unwrap_or("")),
    )
}

fn priority_options(selected: TaskPriority) -> String {
    [
        (TaskPriority::Low, "low"),
        (TaskPriority::Normal, "normal"),
        (TaskPriority::High, "high"),
        (TaskPriority::Urgent, "urgent"),
    ]
    .into_iter()
    .map(|(priority, label)| {
        let mark = if priority == selected {
            " selected"
        } else {
            ""
        };
        format!("<option value=\"{label}\"{mark}>{label}</option>")
    })
    .collect::<String>()
}

fn task_transition_form(
    workflow: &Workflow,
    task: &pad_domain::Task,
    page: &ProjectPage<'_>,
) -> String {
    let id = escape(&workflow.workflow_id);
    let task_id = escape(&task.task_id);
    let tokens = csrf_and_command(
        page.csrf,
        &page_command(page.page_id, &format!("task-transition-{}", task.task_id)),
    );
    let rev = hidden("expected_revision", &workflow.revision.to_string());
    format!(
        "<details><summary>Move task</summary>\
         <form method=\"post\" action=\"/projects/{id}/tasks/{task_id}/transition\">\
         {hidden}{rev}\
         <label>Reason (optional)<input type=\"text\" name=\"reason\" maxlength=\"2048\"></label>\
         <label>Completion note (used by complete)<textarea name=\"completion_note\" rows=\"2\" maxlength=\"4096\"></textarea></label>\
         <button name=\"operation\" value=\"task.ready\">Ready</button>\
         <button name=\"operation\" value=\"task.start\">Start</button>\
         <button name=\"operation\" value=\"task.wait\">Wait</button>\
         <button name=\"operation\" value=\"task.complete\">Complete</button>\
         <button class=\"secondary\" name=\"operation\" value=\"task.cancel\">Cancel</button>\
         </form></details>",
        id = id,
        task_id = task_id,
        hidden = tokens,
        rev = rev,
    )
}

fn transition_form(workflow: &Workflow, page: &ProjectPage<'_>) -> String {
    format!(
        "<p class=\"muted\">Every transition is sent to the kernel; an action \
         the current status does not allow is refused there without changing state.</p>\
         <form method=\"post\" action=\"/projects/{id}/transition\">\
         {hidden}{rev}\
         <label>Reason (optional)<input type=\"text\" name=\"reason\" maxlength=\"2048\"></label>\
         <label>Completion note (used by complete)\
         <textarea name=\"completion_note\" rows=\"2\" maxlength=\"4096\"></textarea></label>\
         <label>Completion evidence, one line per criterion as \
         <code>index: source_ref, source_ref</code>\
         <textarea name=\"evidence\" rows=\"3\"></textarea></label>\
         <button name=\"operation\" value=\"project.activate\">Activate</button>\
         <button name=\"operation\" value=\"project.pause\">Pause</button>\
         <button name=\"operation\" value=\"project.resume\">Resume</button>\
         <button name=\"operation\" value=\"project.block\">Block</button>\
         <button name=\"operation\" value=\"project.unblock\">Unblock</button>\
         <button name=\"operation\" value=\"project.complete\">Complete</button>\
         <button class=\"secondary\" name=\"operation\" value=\"project.cancel\">Cancel</button>\
         <button class=\"secondary\" name=\"operation\" value=\"project.archive\">Archive</button>\
         </form>",
        id = escape(&workflow.workflow_id),
        hidden = csrf_and_command(page.csrf, &page_command(page.page_id, "transition")),
        rev = hidden("expected_revision", &workflow.revision.to_string()),
    )
}

fn decision_form(workflow: &Workflow, page: &ProjectPage<'_>) -> String {
    format!(
        "<form method=\"post\" action=\"/projects/{id}/decisions\">\
         {hidden}{rev}\
         <label>Decision content\
         <textarea name=\"content\" rows=\"3\" maxlength=\"10000\" required></textarea></label>\
         <button>Record decision</button></form>",
        id = escape(&workflow.workflow_id),
        hidden = csrf_and_command(page.csrf, &page_command(page.page_id, "decision")),
        rev = hidden("expected_revision", &workflow.revision.to_string()),
    )
}

fn update_form(workflow: &Workflow, page: &ProjectPage<'_>) -> String {
    format!(
        "<form method=\"post\" action=\"/projects/{id}/update\">\
         {hidden}{rev}\
         <label>Title<input type=\"text\" name=\"title\" maxlength=\"512\" required \
         value=\"{title}\"></label>\
         <label>Objective<textarea name=\"objective\" rows=\"3\" maxlength=\"10000\">\
         {objective}</textarea></label>\
         <label>Completion criteria, one per line\
         <textarea name=\"criteria\" rows=\"4\">{criteria}</textarea></label>\
         <button>Save changes</button></form>",
        id = escape(&workflow.workflow_id),
        hidden = csrf_and_command(page.csrf, &page_command(page.page_id, "update")),
        rev = hidden("expected_revision", &workflow.revision.to_string()),
        title = escape(&workflow.title),
        objective = escape(&workflow.objective),
        criteria = escape(&workflow.completion_criteria.join("\n")),
    )
}

fn approval_form(workflow: &Workflow, page: &ProjectPage<'_>) -> String {
    format!(
        "<p class=\"muted\">Deletion is irreversible and needs a kernel-issued \
         single-use confirmation bound to the current revision. The next page \
         shows the exact scope before you confirm.</p>\
         <form method=\"post\" action=\"/projects/{id}/approval\">\
         {hidden}{rev}\
         <button class=\"danger\">Request deletion confirmation</button></form>",
        id = escape(&workflow.workflow_id),
        hidden = csrf_and_command(page.csrf, &page_command(page.page_id, "approval")),
        rev = hidden("expected_revision", &workflow.revision.to_string()),
    )
}

pub fn approval(
    workflow_id: &str,
    approval: &Approval,
    expected_revision: i64,
    csrf: &str,
    page_id: &str,
) -> String {
    let consequences = approval
        .consequences
        .iter()
        .map(|item| format!("<li>{}</li>", escape(item)))
        .collect::<String>();
    let impact = match approval.impact_level {
        pad_domain::ImpactLevel::I0 => "I0",
        pad_domain::ImpactLevel::I1 => "I1",
        pad_domain::ImpactLevel::I2 => "I2",
        pad_domain::ImpactLevel::I3 => "I3",
        pad_domain::ImpactLevel::I4 => "I4",
    };
    let status = match approval.status {
        pad_domain::ApprovalStatus::Pending => "pending",
        pad_domain::ApprovalStatus::Approved => "approved",
        pad_domain::ApprovalStatus::Rejected => "rejected",
        pad_domain::ApprovalStatus::Expired => "expired",
        pad_domain::ApprovalStatus::Consumed => "consumed",
        pad_domain::ApprovalStatus::Revoked => "revoked",
    };
    shell(
        "Confirm deletion",
        &format!(
            "<header><h1>Confirm deletion</h1>{logout}</header>\
             <div class=\"error\"><strong>{summary}</strong></div>\
             <p><span class=\"badge\">{impact}</span> \
             <span class=\"badge\">{status}</span> \
             <span class=\"muted\">expires {expires}</span></p>\
             <h2>Consequences</h2><ul>{consequences}</ul>\
             <p><strong>Reversibility:</strong> {reversibility}</p>\
             <p><strong>Approval:</strong> {approval_id}</p>\
             <form method=\"post\" action=\"/projects/{workflow_id}/delete\">\
             {hidden}\
             {expected}{confirmation}\
             <button class=\"danger\">Delete project permanently</button></form>\
             <p><a href=\"/projects/{workflow_id}\">Cancel and return to the project</a></p>",
            logout = logout_form(csrf),
            summary = escape(&approval.parameters_summary),
            impact = impact,
            status = status,
            expires = escape(&approval.expires_at),
            consequences = consequences,
            reversibility = escape(&approval.reversibility),
            approval_id = escape(&approval.approval_id),
            workflow_id = escape(workflow_id),
            hidden = csrf_and_command(csrf, &page_command(page_id, "confirm-delete")),
            expected = hidden("expected_revision", &expected_revision.to_string()),
            confirmation = hidden("confirmation_id", &approval.approval_id),
        ),
    )
}

pub fn export(workflow_id: &str, format_label: &str, content: &str, csrf: &str) -> String {
    shell(
        "Export",
        &format!(
            "<header><h1>Export ({format})</h1>{logout}</header>\
             <p class=\"muted\">Read-only export of <code>{workflow_id}</code>.</p>\
             <pre class=\"export\">{content}</pre>\
             <p><a href=\"/projects/{workflow_id}\">Back to the project</a></p>",
            format = escape(format_label),
            logout = logout_form(csrf),
            workflow_id = escape(workflow_id),
            content = escape(content),
        ),
    )
}

pub fn error(heading: &str, detail: &str) -> String {
    shell(
        heading,
        &format!(
            "<h1>{}</h1><div class=\"error\">{}</div>\
             <p><a href=\"/\">Back</a> · <a href=\"/login\">Sign in</a></p>",
            escape(heading),
            escape(detail)
        ),
    )
}

pub fn not_found() -> String {
    error("Not found", "There is no page at this address.")
}

pub fn method_not_allowed() -> String {
    error(
        "Method not allowed",
        "This address accepts only GET or POST.",
    )
}

pub fn unauthenticated() -> String {
    error(
        "Not signed in",
        "The session is missing, expired or revoked. Sign in again; the form you \
         submitted was not applied.",
    )
}

pub fn forbidden(detail: &str) -> String {
    error("Refused", detail)
}

pub fn conflict(detail: &str) -> String {
    error(
        "The project changed",
        &format!(
            "{detail} Reload the project page, review the current state and submit \
             the change again."
        ),
    )
}

pub fn invalid(detail: &str) -> String {
    error("The command was refused", detail)
}

pub fn unavailable(detail: &str) -> String {
    error(
        "Storage or dependency unavailable",
        &format!("{detail} Nothing was changed. Try again once it is reachable."),
    )
}

pub fn internal() -> String {
    error(
        "Internal error",
        "The adapter could not complete the request.",
    )
}

pub fn project_status(status: ProjectStatus) -> &'static str {
    match status {
        ProjectStatus::Draft => "draft",
        ProjectStatus::Active => "active",
        ProjectStatus::Waiting => "waiting",
        ProjectStatus::Blocked => "blocked",
        ProjectStatus::Completed => "completed",
        ProjectStatus::Cancelled => "cancelled",
        ProjectStatus::Archived => "archived",
    }
}

fn data_class(class: DataClass) -> &'static str {
    match class {
        DataClass::D0 => "D0",
        DataClass::D1 => "D1",
        DataClass::D2 => "D2",
        DataClass::D3 => "D3",
        DataClass::Unknown => "unknown",
    }
}

fn task_priority(priority: TaskPriority) -> &'static str {
    match priority {
        TaskPriority::Low => "low",
        TaskPriority::Normal => "normal",
        TaskPriority::High => "high",
        TaskPriority::Urgent => "urgent",
    }
}

fn task_status(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Proposed => "proposed",
        TaskStatus::Ready => "ready",
        TaskStatus::InProgress => "in progress",
        TaskStatus::Waiting => "waiting",
        TaskStatus::Completed => "completed",
        TaskStatus::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_that_looks_like_markup_is_escaped_in_every_page() {
        let page = error("<script>", "<b>bad</b>");
        assert!(page.contains("&lt;script&gt;"), "{page}");
        assert!(!page.contains("<script>"), "{page}");
        assert!(page.contains("&lt;b&gt;bad&lt;/b&gt;"), "{page}");
    }

    #[test]
    fn export_content_is_escaped_too() {
        let page = export("wf-1", "markdown", "<script>alert(1)</script>", "csrf_x");
        assert!(
            page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
            "{page}"
        );
        assert!(!page.contains("<script>alert(1)</script>"), "{page}");
    }
}

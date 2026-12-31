//! How the agent talks to whoever runs it (the chat controller) while it works, and what an approval card carries.

use async_trait::async_trait;
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Risk {
    /// One of the worst commands: the user confirms twice.
    pub critical: bool,
    pub reason: String,
}

/// What the approval card shows and what "allow for this session" covers.
#[derive(Debug, Clone, Default)]
pub struct ApprovalMeta {
    pub read_only: bool,
    /// A destructive command: asked every time, whatever auto-approve, allow rules and session grants say.
    pub risk: Option<Risk>,
    pub description: String,
    pub preview: Option<Value>,
    pub scope: Option<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct Approval {
    pub approved: bool,
    /// Instructions the user gave when refusing.
    pub feedback: Option<String>,
}

/// How the agent talks to whoever runs it (the chat controller) while it works.
#[async_trait]
pub trait Host: Send + Sync {
    fn agent_message(&self, content: &str, streaming: bool, metrics: Option<&Value>);
    fn thinking(&self, content: &str, streaming: bool);
    fn tool_progress(&self, progress: Option<Value>);
    fn tool_log(&self, tool: &str, content: &str, file_path: Option<&str>);
    fn file_change(&self, change: &Value);
    fn status(&self, status: &str);
    fn error(&self, message: &str);
    fn metrics(&self, metrics: &Value);
    fn mode_changed(&self, mode: &str);
    /// The conversation changed (a message was added, the context was compacted): whoever shows it must refresh its token counts.
    fn context_dirty(&self) {}
    /// The active goal (marathon mode or the goal tool), or none once it ends or is complete.
    fn goal(&self, _goal: Option<&str>) {}
    /// The context (what the model receives) changed: the context circle can be refreshed.
    fn context(&self) {}
    async fn approve(&self, tool: &str, parameters: &Value, meta: &ApprovalMeta) -> Approval;
    async fn ask_user(&self, question: &str, options: &[Value], multi_select: bool) -> Option<String>;
    async fn plan_approval(&self, plan: &str) -> (bool, Option<String>);
}
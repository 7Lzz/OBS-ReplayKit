// the InstallProgress of the setup and uninstall windows: every callback goes to the page as a json message in the language of the window, and to the setup log in english. callbacks arrive on the worker thread; post hands them to the message thread
use crate::apply;
use crate::installer_window::InstallProgress;
use crate::setup_locale::Text;
use crate::setup_log;
use serde_json::{Value, json};

pub struct PageProgress {
    post: Box<dyn Fn(Value) + Send + Sync>,
    completed: usize,
    total_steps: usize,
    issues: Vec<String>,
}

impl PageProgress {
    pub fn new<F>(post: F) -> Self
    where
        F: Fn(Value) + Send + Sync + 'static,
    {
        Self {
            post: Box::new(post),
            completed: 0,
            total_steps: 0,
            issues: Vec::new(),
        }
    }

    fn clean(message: &str) -> String {
        let cleaned = message
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if cleaned.chars().count() > 160 {
            format!("{}...", cleaned.chars().take(157).collect::<String>())
        } else {
            cleaned
        }
    }
}

impl InstallProgress for PageProgress {
    fn set_total_steps(&mut self, n: usize) {
        self.total_steps = n;
    }

    fn issues(&self) -> &[String] {
        &self.issues
    }

    fn render(&mut self, completed: usize, title: &Text, detail: &Text, state: &str) {
        self.completed = completed;
        let total = self.total_steps.max(1);
        let pct = 100.0 * (completed.min(total) as f64) / (total as f64);
        (self.post)(json!({
            "type": "step",
            "percent": pct,
            "state": state,
            "title": title.shown,
            "detail": detail.shown,
        }));
        let st_label = if state.is_empty() { "working" } else { state };
        let suffix = if detail.english.is_empty() {
            String::new()
        } else {
            format!(" - {}", detail.english)
        };
        setup_log::line(&format!(
            "[{completed}/{total}] {st_label}: {}{suffix}",
            title.english
        ));
    }

    fn log_line(&mut self, message: &str) {
        let text = message.trim();
        if text.is_empty() {
            return;
        }
        setup_log::line(text);
        (self.post)(json!({ "type": "log", "line": text }));
        if apply::looks_like_issue(text) {
            self.add_issue(&Text::same(text));
        }
    }

    fn add_issue(&mut self, message: &Text) {
        let cleaned = Self::clean(&message.shown);
        if cleaned.is_empty() || self.issues.contains(&cleaned) {
            return;
        }
        self.issues.push(cleaned);
        // what made the run incomplete is in the log, not only in the count at its end
        setup_log::line(&format!("issue: {}", Self::clean(&message.english)));
    }

    fn sub_progress(&mut self, fraction: f64, detail: &str) {
        let total = self.total_steps.max(1);
        let frac = fraction.clamp(0.0, 1.0);
        let pct = 100.0 * (self.completed as f64 / total as f64 + frac / total as f64);
        let mut o = json!({
            "type": "step",
            "percent": pct,
            "state": "",
        });
        if !detail.is_empty()
            && let Some(m) = o.as_object_mut()
        {
            m.insert("detail".into(), Value::String(detail.to_string()));
        }
        (self.post)(o);
    }
}

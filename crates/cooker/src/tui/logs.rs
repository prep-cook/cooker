//! Go's logs tab (internal/tui/logs_tab.go): the embedded server's log hook in
//! standalone mode, else the server's log every two seconds.
use ck_config::gostr::GoStr;
use std::sync::Arc;
use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;

use super::client::{Client, LogPage};
use super::i18n::t;
use super::style::{self as s, Doc};
use super::widgets::Viewport;
use super::{Cmd, LogHook, Msg, cmd};

const MAX_LINES: usize = 5000;
/// Lines asked of the server in one read.
const PAGE: usize = 200;
const HEADER_ROWS: usize = 4;

pub struct LogsTab {
    client: Arc<Client>,
    hook: Option<Arc<LogHook>>,
    pub vp: Viewport,
    pub lines: Vec<String>,
    pub auto_scroll: bool,
    width: usize,
    pub filter: &'static str,
    /// Where the next read of the server's log starts.
    marker: Option<String>,
    last_err: Option<String>,
    /// The document in `vp` is out of date.
    dirty: bool,
}

impl LogsTab {
    pub fn new(client: Arc<Client>, hook: Option<Arc<LogHook>>) -> Self {
        LogsTab {
            client,
            hook,
            vp: Viewport::default(),
            lines: Vec::new(),
            auto_scroll: true,
            width: 0,
            filter: "",
            marker: None,
            last_err: None,
            dirty: true,
        }
    }

    /// Go `Init`: wait on the hook, else fetch.
    pub fn init(&self) -> Cmd {
        match &self.hook {
            Some(hook) => {
                let hook = hook.clone();
                cmd(async move { Msg::LogLine(hook.next().await) })
            }
            None => self.fetch(),
        }
    }

    fn fetch(&self) -> Cmd {
        let (client, marker) = (self.client.clone(), self.marker.clone());
        cmd(async move { Msg::LogsPoll(client.get_logs(marker.as_deref(), PAGE).await) })
    }

    pub fn set_size(&mut self, width: usize, height: usize) {
        self.width = width;
        self.vp.height = height;
        self.dirty = true;
    }

    fn sync(&mut self) {
        if std::mem::take(&mut self.dirty) {
            let doc = self.render();
            self.vp.set_content(doc);
            if self.auto_scroll {
                self.vp.goto_bottom();
            }
        }
    }

    pub fn locale(&mut self) {
        self.dirty = true;
    }

    fn append(&mut self, lines: impl IntoIterator<Item = String>) {
        let before = self.lines.len();
        self.lines.extend(lines);
        self.dirty |= self.lines.len() != before;
        if self.lines.len() > MAX_LINES {
            self.lines.drain(..self.lines.len() - MAX_LINES);
        }
    }

    /// Takes in one read of the server's log; true when more may be waiting.
    fn polled(&mut self, result: Result<LogPage, String>) -> bool {
        match result {
            Ok(page) => {
                let had_error = self.last_err.take().is_some();
                self.dirty |= had_error || page.reset;
                if page.reset {
                    self.lines.clear();
                }
                // The first read and a restart answer the newest lines, with none behind them.
                let more = self.marker.is_some() && !page.reset && page.lines.len() >= PAGE;
                self.marker = page.marker;
                self.append(page.lines);
                more
            }
            Err(e) => {
                self.dirty |= self.last_err.as_ref() != Some(&e);
                self.last_err = Some(e);
                false
            }
        }
    }

    pub fn message(&mut self, msg: Msg) -> Vec<Cmd> {
        match msg {
            Msg::LogsTick if self.hook.is_none() => vec![self.fetch()],
            Msg::LogsPoll(result) if self.hook.is_none() => {
                if self.polled(result) {
                    return vec![self.fetch()];
                }
                vec![cmd(async {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    Msg::LogsTick
                })]
            }
            Msg::LogLine(line) => {
                self.append([line]);
                vec![self.init()]
            }
            _ => Vec::new(),
        }
    }

    pub fn key(&mut self, key: &str) -> Vec<Cmd> {
        match key {
            "a" => {
                self.vp.fit(self.row_count(), true);
                self.auto_scroll = !self.auto_scroll;
                self.update_header();
            }
            "c" => {
                self.lines.clear();
                self.last_err = None;
                self.dirty = true;
            }
            "1" | "2" | "3" | "4" => {
                self.filter = ["", "info", "warn", "error"][usize::from(key.as_bytes()[0] - b'1')];
                self.dirty = true;
            }
            _ => {
                let rows = self.row_count();
                if self.dirty {
                    // Scrolling needs the new bounds, not a rendered document.
                    self.vp.fit(rows, self.auto_scroll);
                }
                let was_at_bottom = self.vp.at_bottom(rows);
                self.vp.key_with_lines(key, rows);
                if self.vp.at_bottom(rows) {
                    self.auto_scroll = true;
                } else if was_at_bottom {
                    self.auto_scroll = false;
                }
                self.update_header();
            }
        }
        Vec::new()
    }

    fn update_header(&mut self) {
        if !self.dirty {
            self.vp.set_line(0, self.header());
        }
    }

    fn row_count(&self) -> usize {
        if !self.dirty {
            return self.vp.line_count();
        }
        let body = if self.lines.is_empty() {
            1
        } else if self.filter.is_empty() {
            self.lines.len()
        } else {
            self.lines.iter().filter(|line| self.matches(line)).count()
        };
        HEADER_ROWS + usize::from(self.last_err.is_some()) + body
    }

    /// Go `matchLevel`.
    fn matches(&self, line: &str) -> bool {
        match self.filter {
            "error" => line.contains("[error]") || line.contains("[fatal]") || line.contains("[panic]"),
            "warn" => line.contains("[warn") || line.contains("[error]") || line.contains("[fatal]"),
            "info" => !line.contains("[debug]"),
            _ => true,
        }
    }

    pub fn render_into(&mut self, area: Rect, buf: &mut Buffer) {
        self.sync();
        self.vp.render(area, buf);
    }

    /// The first line: scrolling, filter and line count.
    fn header(&self) -> Line<'static> {
        let scroll = if self.auto_scroll {
            s::span(t("logs_auto_scroll"), s::success())
        } else {
            s::span(t("logs_paused"), s::warning())
        };
        let filter = if self.filter.is_empty() {
            "ALL".to_owned()
        } else {
            format!("{}+", self.filter.go_upper())
        };
        Line::from(vec![
            s::span(format!(" {}  ", t("logs_title")), s::title()),
            scroll.patch_style(Style::new().add_modifier(ratatui::style::Modifier::BOLD)),
            s::span(
                format!(
                    "  {}: {filter}  {}: {}",
                    t("logs_filter"),
                    t("logs_lines"),
                    self.lines.len()
                ),
                s::title(),
            ),
        ])
    }

    /// Go `renderLogs`.
    fn render(&self) -> Doc {
        let mut doc = Doc::default();
        doc.0.push(self.header());
        doc.blank();
        doc.text(t("logs_help"), s::help());
        doc.text("─".repeat(self.width), Style::new());
        if let Some(err) = &self.last_err {
            doc.text(format!("{}{err}", t("error_prefix")), s::error());
        }
        if self.lines.is_empty() {
            doc.text(t("logs_waiting"), s::subtitle());
            return doc;
        }
        for line in self.lines.iter().filter(|l| self.matches(l)) {
            // Go `styleLine`.
            let style = if line.contains("[error]") || line.contains("[fatal]") {
                s::fg(s::ERROR)
            } else if line.contains("[warn") {
                s::fg(s::WARNING)
            } else if line.contains("[info") {
                s::fg(s::INFO)
            } else if line.contains("[debug]") {
                s::fg(s::MUTED)
            } else {
                Style::new()
            };
            doc.text(line.clone(), style);
        }
        doc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_follow_go_match_level() {
        let mut tab = LogsTab::new(Arc::new(Client::new("", "")), None);
        let lines = [
            "[debug] d",
            "[info ] i",
            "[warn ] w",
            "[error] e",
            "[fatal] f",
            "[panic] p",
        ];
        let shown = |tab: &LogsTab| lines.iter().filter(|l| tab.matches(l)).count();
        assert_eq!(shown(&tab), 6);
        tab.filter = "info";
        assert_eq!(shown(&tab), 5);
        tab.filter = "warn";
        assert_eq!(shown(&tab), 3);
        tab.filter = "error";
        assert_eq!(shown(&tab), 3);
    }

    fn page(count: usize, marker: &str, reset: bool) -> Result<LogPage, String> {
        Ok(LogPage {
            lines: vec!["[info ] line".into(); count],
            marker: Some(marker.into()),
            reset,
        })
    }

    fn tab() -> LogsTab {
        let mut tab = LogsTab::new(Arc::new(Client::new("", "")), None);
        tab.set_size(80, 4);
        tab
    }

    #[test]
    fn reads_follow_the_marker_without_repeating_lines() {
        let mut tab = tab();
        assert!(!tab.polled(page(PAGE, "a", false)), "the first read is the newest");
        assert!(tab.polled(page(PAGE, "b", false)), "a full page may have more");
        assert_eq!(tab.lines.len(), 2 * PAGE);
        assert!(!tab.polled(page(PAGE, "c", true)));
        assert_eq!((tab.lines.len(), tab.marker.as_deref()), (PAGE, Some("c")));
        tab.sync();
        assert!(!tab.polled(page(0, "c", false)));
        assert!(!tab.dirty, "an unchanged read rebuilds nothing");
    }

    #[tokio::test]
    async fn a_full_incremental_page_fetches_the_next_marker_without_a_tick() {
        let app = axum::Router::new().route(
            "/admin/v0/logs",
            axum::routing::get(|uri: axum::http::Uri| async move {
                assert_eq!(uri.query(), Some(format!("limit={PAGE}&marker=b").as_str()));
                axum::Json(serde_json::json!({"lines": ["next"]}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut tab = LogsTab::new(Arc::new(Client::new(&base, "")), None);
        assert_eq!(tab.message(Msg::LogsPoll(page(PAGE, "a", false))).len(), 1);
        let mut cmds = tab.message(Msg::LogsPoll(page(PAGE, "b", false)));
        assert_eq!(cmds.len(), 1);
        let Msg::LogsPoll(Ok(next)) = cmds.pop().unwrap().await else {
            panic!("the next command must read, not wait for a tick");
        };
        assert_eq!(next.lines, ["next"]);
        server.abort();
        let _ = server.await;
    }

    #[test]
    fn updates_and_filter_keys_render_together() {
        let mut tab = tab();
        tab.sync();
        let before = tab.vp.text();
        tab.append(std::iter::repeat_n("[info ] new".into(), 20).chain(["[error] visible".into()]));
        tab.key("4");
        tab.key("up");
        assert_eq!(tab.vp.text(), before, "keys do not rebuild the document");
        let area = Rect::new(0, 0, 80, 4);
        tab.render_into(area, &mut Buffer::empty(area));
        let text = tab.vp.text();
        assert_eq!(text.last().unwrap(), "[error] visible");
        assert_eq!(text.len(), HEADER_ROWS + 1);
        assert!(!tab.dirty);
    }

    #[test]
    fn a_paused_view_stays_where_it_is() {
        let mut tab = tab();
        tab.polled(page(20, "a", false));
        tab.sync();
        let following = tab.vp.text()[0].clone();
        tab.key("up");
        assert!(!tab.auto_scroll);
        assert_ne!(tab.vp.text()[0], following, "the header says that it paused");
        let offset = tab.vp.offset;
        tab.polled(page(5, "b", false));
        tab.sync();
        assert_eq!(tab.vp.offset, offset);
        tab.key("a");
        assert!(tab.vp.at_bottom(tab.row_count()));
    }
}

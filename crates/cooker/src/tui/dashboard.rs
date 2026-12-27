//! Go's dashboard tab (internal/tui/dashboard.go): connection, key and auth-file
//! cards, and the current config.
use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

use super::client::{Client, ClientKey, Object};
use super::i18n::t;
use super::style::{self as s, Doc, plain, span};
use super::widgets::Viewport;
use super::{Cmd, Msg, cmd};

/// Go's `dashboardDataMsg`.
pub struct Data {
    pub(super) config: Option<Object>,
    pub(super) auth_files: Vec<Object>,
    pub(super) api_keys: Vec<ClientKey>,
    pub(super) err: Option<String>,
}

pub struct Dashboard {
    client: Arc<Client>,
    pub vp: Viewport,
    width: usize,
    last: Option<Data>,
}

impl Dashboard {
    pub fn new(client: Arc<Client>) -> Self {
        Dashboard {
            client,
            vp: Viewport::default(),
            width: 0,
            last: None,
        }
    }

    /// Go `fetchData`: config, auth files and API keys; the first error wins.
    pub fn fetch(&self) -> Cmd {
        let client = self.client.clone();
        cmd(async move {
            let config = client.get_config().await;
            let files = client.get_auth_files().await;
            let keys = client.get_client_keys().await;
            let err = [config.as_ref().err(), files.as_ref().err(), keys.as_ref().err()]
                .into_iter()
                .flatten()
                .next()
                .cloned();
            Msg::Dashboard(Data {
                config: config.ok(),
                auth_files: files.unwrap_or_default(),
                api_keys: keys.unwrap_or_default(),
                err,
            })
        })
    }

    pub fn set_size(&mut self, width: usize, height: usize) {
        self.width = width;
        self.vp.height = height;
    }

    pub fn data(&mut self, data: Data) {
        match data.err {
            Some(err) => {
                let mut doc = Doc::default();
                doc.text(format!("{}{err}", t("error_prefix")), s::error());
                self.vp.set_content(doc);
            }
            None => {
                self.last = Some(data);
                self.vp.set_content(self.render());
            }
        }
    }

    /// Go's `localeChangedMsg`: re-render the cached data, then fetch again.
    pub fn locale(&mut self) -> Vec<Cmd> {
        self.vp.set_content(self.render());
        vec![self.fetch()]
    }

    pub fn key(&mut self, key: &str) -> Vec<Cmd> {
        if key == "r" {
            return vec![self.fetch()];
        }
        self.vp.key(key);
        Vec::new()
    }

    pub fn render_into(&self, area: Rect, buf: &mut Buffer) {
        self.vp.render(area, buf);
    }

    /// Go `renderDashboard`.
    fn render(&self) -> Doc {
        let (cfg, files, keys) = match &self.last {
            Some(d) => (d.config.as_ref(), d.auth_files.as_slice(), d.api_keys.as_slice()),
            None => (None, &[][..], &[][..]),
        };
        let mut doc = Doc::default();
        doc.title(t("dashboard_title"));
        doc.text(t("dashboard_help"), s::help());
        doc.blank();
        doc.line(vec![
            span(t("connected"), s::bold(s::SUCCESS)),
            plain(format!("  {}", self.client.base_url())),
        ]);
        doc.blank();

        // Two borders on each card and the space between them.
        let card_width = if self.width > 0 {
            (self.width.saturating_sub(5) / 2).max(18)
        } else {
            25
        };
        let active = files.iter().filter(|f| !s::get_bool(f, "disabled")).count();
        let cards = [
            (
                format!("🔑 {}", keys.len()),
                Color::Indexed(111),
                t("client_keys").to_owned(),
            ),
            (
                format!("📄 {}", files.len()),
                Color::Indexed(76),
                format!("{} ({active} {})", t("auth_files_label"), t("active_suffix")),
            ),
        ];
        // lipgloss: rounded border (color 240), padding 0 1, Width (with padding),
        // Height 2 and text wrapped to fit; the cards joined top-aligned with a space.
        let border = s::fg(Color::Indexed(240));
        let inner = card_width.saturating_sub(2);
        let card = |(value, color, label): &(String, Color, String)| {
            let mut rows: Vec<(String, Style)> = s::wrap_words(value, inner)
                .into_iter()
                .map(|l| (l, s::bold(*color)))
                .collect();
            rows.extend(s::wrap_words(label, inner).into_iter().map(|l| (l, s::fg(s::MUTED))));
            let mut out = vec![vec![span(format!("╭{}╮", "─".repeat(card_width)), border)]];
            for (text, style) in rows {
                out.push(vec![
                    span("│ ", border),
                    span(s::pad(&text, inner), style),
                    span(" │", border),
                ]);
            }
            out.push(vec![span(format!("╰{}╯", "─".repeat(card_width)), border)]);
            out
        };
        let (left, right) = (card(&cards[0]), card(&cards[1]));
        for row in 0..left.len().max(right.len()) {
            let blank = || vec![plain(" ".repeat(card_width + 2))];
            let mut line = left.get(row).cloned().unwrap_or_else(blank);
            line.push(plain(" "));
            line.extend(right.get(row).cloned().unwrap_or_else(blank));
            doc.line(line);
        }
        doc.blank();

        doc.text(t("current_config"), s::bold(s::HIGHLIGHT));
        doc.text("─".repeat(self.width.min(60)), Style::new());
        if let Some(cfg) = cfg {
            // The server counts usage only when this is true.
            let usage = cfg
                .get("observability")
                .and_then(|v| v.get("usage"))
                .and_then(|v| v.get("usage-statistics-enabled"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let bool_text = |b: bool| if b { t("bool_yes") } else { t("bool_no") }.to_owned();
            let mut items = vec![
                (
                    t("debug_mode"),
                    bool_text(
                        super::client::value_at(cfg, "observability/logs/debug")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false),
                    ),
                ),
                (t("usage_stats"), bool_text(usage)),
                (
                    t("log_to_file"),
                    bool_text(
                        super::client::value_at(cfg, "observability/logs/logging-to-file")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false),
                    ),
                ),
                (
                    t("retry_count"),
                    super::client::value_at(cfg, "routing/retry/request-retry")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0)
                        .to_string(),
                ),
            ];
            let proxy = super::client::value_at(cfg, "requests/proxy-url")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if !proxy.is_empty() {
                items.push((t("proxy_url"), proxy));
            }
            items.push((t("routing_strategy"), super::config::strategy(cfg)));
            for (label, value) in items {
                doc.line(vec![
                    plain("  "),
                    span(s::pad(&format!("{label}:"), 24), s::bold(s::INFO)),
                    plain(" "),
                    span(value, s::value()),
                ]);
            }
        }
        doc.blank();
        doc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_fit_the_screen() {
        let mut tab = Dashboard::new(Arc::new(Client::new("", "")));
        for width in [41, 80, 112, 113] {
            tab.set_size(width, 100);
            tab.data(Data {
                config: None,
                auth_files: Vec::new(),
                api_keys: Vec::new(),
                err: None,
            });
            let cards = tab.vp.text().into_iter().find(|l| l.starts_with('╭')).unwrap();
            let used = s::width(&cards);
            assert!(used <= width && used + 2 >= width, "{width}: {used}");
        }
    }

    #[test]
    fn chinese_dashboard_renders_at_thirty_columns() {
        use super::super::i18n;
        let _locale = i18n::LOCALE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let was_chinese = i18n::current_locale() == "zh";
        i18n::set_chinese(true);
        let area = Rect::new(0, 0, 30, 20);
        let mut screen = Buffer::empty(area);
        let mut tab = Dashboard::new(Arc::new(Client::new("", "")));
        tab.set_size(30, 20);
        tab.data(Data {
            config: None,
            auth_files: Vec::new(),
            api_keys: Vec::new(),
            err: None,
        });
        tab.render_into(area, &mut screen);
        i18n::set_chinese(was_chinese);

        let row = |y| (0..area.width).map(|x| screen[(x, y)].symbol()).collect::<String>();
        assert!(row(0).replace(' ', "").contains("仪表盘"));
        assert_eq!(row(6), "╭──────────────────╮ ╭────────");
        assert!(row(8).replace(' ', "").contains("客户端访问密钥"));
        assert!((0..area.height).any(|y| row(y).replace(' ', "").starts_with("当前配置")));
    }

    #[test]
    fn dashboard_renders_errors_in_chinese() {
        use super::super::i18n;
        let _locale = i18n::LOCALE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let was_chinese = i18n::current_locale() == "zh";
        i18n::set_chinese(true);
        let mut tab = Dashboard::new(Arc::new(Client::new("", "")));
        tab.set_size(80, 20);
        tab.data(Data {
            config: None,
            auth_files: Vec::new(),
            api_keys: Vec::new(),
            err: Some("offline".into()),
        });
        let text = tab.vp.text();
        i18n::set_chinese(was_chinese);
        assert!(text.iter().any(|line| line.contains("⚠ 错误: offline")), "{text:?}");
    }

    #[test]
    fn unset_settings_show_the_servers_defaults() {
        let _locale = super::super::i18n::LOCALE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut tab = Dashboard::new(Arc::new(Client::new("", "")));
        tab.set_size(80, 100);
        for (config, strategy) in [
            (serde_json::json!({}), "random"),
            (serde_json::json!({"routing": {"strategy": "  "}}), "random"),
            (serde_json::json!({"routing": {"strategy": "fill-first"}}), "fill-first"),
        ] {
            tab.data(Data {
                config: config.as_object().cloned(),
                auth_files: Vec::new(),
                api_keys: Vec::new(),
                err: None,
            });
            let text = tab.vp.text();
            let value = |label: &str| {
                let line = text.iter().find(|l| l.contains(label)).unwrap();
                line.split(':').nth(1).unwrap().trim().to_owned()
            };
            assert_eq!(value("Routing Strategy:"), strategy, "{config}");
            assert_eq!(value("Usage Statistics:"), "No", "{config}");
        }
    }
}

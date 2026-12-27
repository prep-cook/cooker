//! Go's TUI strings (internal/tui/i18n.go): English by default, `L` toggles Chinese;
//! a key missing from the active locale falls back to English, then to the key.
use std::sync::atomic::{AtomicBool, Ordering};

static CHINESE: AtomicBool = AtomicBool::new(false);

/// Go `ToggleLocale`.
pub fn toggle_locale() {
    CHINESE.fetch_xor(true, Ordering::Relaxed);
}

/// Go `SetLocale` for the two locales.
#[cfg(test)]
pub fn set_chinese(on: bool) {
    CHINESE.store(on, Ordering::Relaxed);
}

/// Serializes tests that switch the process-wide locale.
#[cfg(test)]
pub static LOCALE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Go `CurrentLocale`.
#[cfg(test)]
pub fn current_locale() -> &'static str {
    if CHINESE.load(Ordering::Relaxed) { "zh" } else { "en" }
}

/// Go `T`.
pub fn t(key: &'static str) -> &'static str {
    let lookup = |table: &[(&'static str, &'static str)]| table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    let active = if CHINESE.load(Ordering::Relaxed) {
        lookup(ZH)
    } else {
        None
    };
    active.or_else(|| lookup(EN)).unwrap_or(key)
}

/// Go `TabNames`.
pub fn tab_names() -> [&'static str; 6] {
    if CHINESE.load(Ordering::Relaxed) {
        ["仪表盘", "配置", "认证文件", "API 密钥", "OAuth", "日志"]
    } else {
        ["Dashboard", "Config", "Auth Files", "API Keys", "OAuth", "Logs"]
    }
}

/// Go `fmt.Sprintf(T(key), arg)` for the one-verb strings (`%s` or `%d`).
pub fn tf(key: &'static str, arg: impl std::fmt::Display) -> String {
    let template = t(key);
    match template.find("%s").or_else(|| template.find("%d")) {
        Some(at) => format!("{}{arg}{}", &template[..at], &template[at + 2..]),
        None => template.to_owned(),
    }
}

const ZH: &[(&str, &str)] = &[
    ("enter_save", "Enter: 保存"),
    ("esc_cancel", "Esc: 取消"),
    ("enter_submit", "Enter: 提交"),
    ("not_set", "(未设置)"),
    ("error_prefix", "⚠ 错误: "),
    ("status_left", " cooker 管理终端"),
    ("status_right", "Tab/Shift+Tab: 切换 • L: 语言 • q/Ctrl+C: 退出 "),
    ("auth_gate_title", "🔐 连接管理 API"),
    ("auth_gate_help", " 请输入管理密码并按 Enter 连接"),
    ("auth_gate_password", "密码"),
    ("auth_gate_enter", " Enter: 连接 • q/Ctrl+C: 退出 • L: 语言"),
    ("auth_gate_connecting", "正在连接..."),
    ("auth_gate_connect_fail", "连接失败：%s"),
    ("auth_gate_password_required", "请输入密码"),
    ("dashboard_title", "📊 仪表盘"),
    ("dashboard_help", " [r] 刷新 • [↑↓] 滚动"),
    ("connected", "● 已连接"),
    ("client_keys", "客户端访问密钥"),
    ("auth_files_label", "认证文件"),
    ("active_suffix", "活跃"),
    ("current_config", "当前配置"),
    ("debug_mode", "启用调试模式"),
    ("usage_stats", "启用使用统计"),
    ("log_to_file", "启用日志记录到文件"),
    ("retry_count", "重试次数"),
    ("proxy_url", "代理 URL"),
    ("routing_strategy", "路由策略"),
    ("bool_yes", "是 ✓"),
    ("bool_no", "否"),
    ("config_title", "⚙ 配置"),
    ("config_help1", "  [↑↓/jk] 导航 • [Enter/Space] 编辑 • [r] 刷新"),
    (
        "config_help2",
        "  布尔: Enter 切换 • 文本/数字: Enter 输入, Enter 确认, Esc 取消",
    ),
    ("updated_ok", "✓ 更新成功"),
    ("no_config", "  未加载配置"),
    ("invalid_int", "无效整数"),
    ("section_server", "服务器"),
    ("section_logging", "日志与统计"),
    ("section_routing", "路由"),
    ("section_other", "其他"),
    ("auth_title", "🔑 认证文件"),
    (
        "auth_help1",
        " [↑↓/jk] 导航 • [Enter] 展开 • [e] 启用/停用 • [d] 删除 • [r] 刷新 • [R] 刷新凭证",
    ),
    (
        "auth_help2",
        " [1] 编辑 prefix • [2] 编辑 proxy_url • [3] 编辑 priority",
    ),
    ("no_auth_files", "  无认证文件"),
    ("confirm_delete", "⚠ 删除 %s? [y/n]"),
    ("deleted", "已删除 %s"),
    ("enabled", "已启用"),
    ("disabled", "已停用"),
    ("refreshed_auth", "已刷新凭证 %s"),
    ("updated_field", "已更新 %s 的 %s"),
    ("status_active", "活跃"),
    ("status_disabled", "已停用"),
    ("keys_title", "🔐 API 密钥"),
    (
        "keys_help",
        " [↑↓/jk] 导航 • [a] 添加 • [e] 编辑 • [d] 删除 • [c] 显示并复制 • [r] 刷新",
    ),
    ("no_keys", "  无 API Key，按 [a] 添加"),
    ("access_keys", "Access API Keys"),
    ("confirm_delete_key", "⚠ 确认删除 %s? [y/n]"),
    ("key_added", "已添加 API Key"),
    ("key_updated", "已更新 API Key"),
    ("key_deleted", "已删除 API Key"),
    ("key_changed", "✗ API Key 列表已变化，操作已取消"),
    ("copied", "✓ 已复制到剪贴板"),
    ("new_key_prompt", "  New Key: "),
    ("edit_key_prompt", "  Edit Key: "),
    ("enter_add", "    Enter: 添加 • Esc: 取消"),
    ("enter_save_esc", "    Enter: 保存 • Esc: 取消"),
    ("oauth_title", "🔐 OAuth 登录"),
    ("oauth_select", "  选择提供商并按 [Enter] 开始 OAuth 登录:"),
    ("oauth_help", "  [↑↓/jk] 导航 • [Enter] 登录 • [Esc] 清除状态"),
    ("oauth_initiating", "⏳ 正在初始化 %s 登录..."),
    ("oauth_success", "认证成功! 请刷新 Auth Files 标签查看新凭证。"),
    ("oauth_completed", "认证流程已完成。"),
    ("oauth_failed", "认证失败"),
    ("oauth_timeout", "OAuth 流程超时"),
    ("oauth_status_error", "无法查询 OAuth 状态"),
    ("oauth_press_esc", "  按 [Esc] 取消"),
    ("oauth_auth_url", "  授权链接:"),
    (
        "oauth_remote_hint",
        "  远程浏览器模式：在浏览器中打开上述链接完成授权后，将回调 URL 粘贴到下方。",
    ),
    ("oauth_callback_url", "  回调 URL:"),
    ("oauth_press_c", "  按 [c] 输入回调 URL • [Esc] 返回"),
    ("oauth_submitting", "⏳ 提交回调中..."),
    ("oauth_submit_ok", "✓ 回调已提交，等待处理..."),
    ("oauth_submit_fail", "✗ 提交回调失败"),
    ("oauth_waiting", "  等待认证中..."),
    ("oauth_user_code", "  用户码:"),
    (
        "oauth_device_hint",
        "  设备码登录：在浏览器打开上述链接并确认授权，无需粘贴回调 URL。",
    ),
    ("oauth_device_expires", "  设备码将在 %d 秒后过期。"),
    ("logs_title", "📋 日志"),
    ("logs_auto_scroll", "● 自动滚动"),
    ("logs_paused", "○ 已暂停"),
    ("logs_filter", "过滤"),
    ("logs_lines", "行数"),
    (
        "logs_help",
        " [a] 自动滚动 • [c] 清除 • [1] 全部 [2] info+ [3] warn+ [4] error • [↑↓] 滚动",
    ),
    ("logs_waiting", "  等待日志输出..."),
];

const EN: &[(&str, &str)] = &[
    ("enter_save", "Enter: Save"),
    ("esc_cancel", "Esc: Cancel"),
    ("enter_submit", "Enter: Submit"),
    ("not_set", "(not set)"),
    ("error_prefix", "⚠ Error: "),
    ("status_left", " cooker Management TUI"),
    ("status_right", "Tab/Shift+Tab: switch • L: lang • q/Ctrl+C: quit "),
    ("auth_gate_title", "🔐 Connect Management API"),
    (
        "auth_gate_help",
        " Enter management password and press Enter to connect",
    ),
    ("auth_gate_password", "Password"),
    ("auth_gate_enter", " Enter: connect • q/Ctrl+C: quit • L: lang"),
    ("auth_gate_connecting", "Connecting..."),
    ("auth_gate_connect_fail", "Connection failed: %s"),
    ("auth_gate_password_required", "password is required"),
    ("dashboard_title", "📊 Dashboard"),
    ("dashboard_help", " [r] Refresh • [↑↓] Scroll"),
    ("connected", "● Connected"),
    ("client_keys", "Client Access Keys"),
    ("auth_files_label", "Auth Files"),
    ("active_suffix", "active"),
    ("current_config", "Current Config"),
    ("debug_mode", "Debug Mode"),
    ("usage_stats", "Usage Statistics"),
    ("log_to_file", "Log to File"),
    ("retry_count", "Retry Count"),
    ("proxy_url", "Proxy URL"),
    ("routing_strategy", "Routing Strategy"),
    ("bool_yes", "Yes ✓"),
    ("bool_no", "No"),
    ("config_title", "⚙ Configuration"),
    ("config_help1", "  [↑↓/jk] Navigate • [Enter/Space] Edit • [r] Refresh"),
    (
        "config_help2",
        "  Bool: Enter to toggle • String/Int: Enter to type, Enter to confirm, Esc to cancel",
    ),
    ("updated_ok", "✓ Updated successfully"),
    ("no_config", "  No configuration loaded"),
    ("invalid_int", "invalid integer"),
    ("section_server", "Server"),
    ("section_logging", "Logging & Stats"),
    ("section_routing", "Routing"),
    ("section_other", "Other"),
    ("auth_title", "🔑 Auth Files"),
    (
        "auth_help1",
        " [↑↓/jk] Navigate • [Enter] Expand • [e] Enable/Disable • [d] Delete • [r] Refresh • [R] Refresh Token",
    ),
    (
        "auth_help2",
        " [1] Edit prefix • [2] Edit proxy_url • [3] Edit priority",
    ),
    ("no_auth_files", "  No auth files found"),
    ("confirm_delete", "⚠ Delete %s? [y/n]"),
    ("deleted", "Deleted %s"),
    ("enabled", "Enabled"),
    ("disabled", "Disabled"),
    ("refreshed_auth", "Refreshed credential %s"),
    ("updated_field", "Updated %s on %s"),
    ("status_active", "active"),
    ("status_disabled", "disabled"),
    ("keys_title", "🔐 API Keys"),
    (
        "keys_help",
        " [↑↓/jk] Navigate • [a] Add • [e] Edit • [d] Delete • [c] Reveal & Copy • [r] Refresh",
    ),
    ("no_keys", "  No API Keys. Press [a] to add"),
    ("access_keys", "Access API Keys"),
    ("confirm_delete_key", "⚠ Delete %s? [y/n]"),
    ("key_added", "API Key added"),
    ("key_updated", "API Key updated"),
    ("key_deleted", "API Key deleted"),
    ("key_changed", "✗ The API key list changed; the action was cancelled"),
    ("copied", "✓ Copied to clipboard"),
    ("new_key_prompt", "  New Key: "),
    ("edit_key_prompt", "  Edit Key: "),
    ("enter_add", "    Enter: Add • Esc: Cancel"),
    ("enter_save_esc", "    Enter: Save • Esc: Cancel"),
    ("oauth_title", "🔐 OAuth Login"),
    (
        "oauth_select",
        "  Select a provider and press [Enter] to start OAuth login:",
    ),
    ("oauth_help", "  [↑↓/jk] Navigate • [Enter] Login • [Esc] Clear status"),
    ("oauth_initiating", "⏳ Initiating %s login..."),
    (
        "oauth_success",
        "Authentication successful! Refresh Auth Files tab to see the new credential.",
    ),
    ("oauth_completed", "Authentication flow completed."),
    ("oauth_failed", "Authentication failed"),
    ("oauth_timeout", "OAuth flow timed out"),
    ("oauth_status_error", "Failed to query OAuth status"),
    ("oauth_press_esc", "  Press [Esc] to cancel"),
    ("oauth_auth_url", "  Authorization URL:"),
    (
        "oauth_remote_hint",
        "  Remote browser mode: Open the URL above in browser, paste the callback URL below after authorization.",
    ),
    ("oauth_callback_url", "  Callback URL:"),
    ("oauth_press_c", "  Press [c] to enter callback URL • [Esc] to go back"),
    ("oauth_submitting", "⏳ Submitting callback..."),
    ("oauth_submit_ok", "✓ Callback submitted, waiting..."),
    ("oauth_submit_fail", "✗ Callback submission failed"),
    ("oauth_waiting", "  Waiting for authentication..."),
    ("oauth_user_code", "  User code:"),
    (
        "oauth_device_hint",
        "  Device-code login: open the URL above and approve access. No callback URL paste is required.",
    ),
    ("oauth_device_expires", "  Device code expires in %d seconds."),
    ("logs_title", "📋 Logs"),
    ("logs_auto_scroll", "● AUTO-SCROLL"),
    ("logs_paused", "○ PAUSED"),
    ("logs_filter", "Filter"),
    ("logs_lines", "Lines"),
    (
        "logs_help",
        " [a] Auto-scroll • [c] Clear • [1] All [2] info+ [3] warn+ [4] error • [↑↓] Scroll",
    ),
    ("logs_waiting", "  Waiting for log output..."),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locales_fall_back_like_go() {
        let _locale = LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        set_chinese(false);
        assert_eq!(current_locale(), "en");
        assert_eq!(t("dashboard_title"), "📊 Dashboard");
        assert_eq!(t("no_such_key"), "no_such_key");
        assert_eq!(tf("confirm_delete", "a.json"), "⚠ Delete a.json? [y/n]");
        assert_eq!(tf("oauth_device_expires", 90), "  Device code expires in 90 seconds.");
        toggle_locale();
        assert_eq!(t("dashboard_title"), "📊 仪表盘");
        assert_eq!(tab_names()[0], "仪表盘");
        toggle_locale();
        assert_eq!(current_locale(), "en");
    }

    #[test]
    fn both_locales_carry_every_key() {
        fn keys(table: &[(&'static str, &'static str)]) -> std::collections::BTreeSet<&'static str> {
            table.iter().map(|(k, _)| *k).collect()
        }
        assert_eq!(keys(ZH), keys(EN));
    }
}

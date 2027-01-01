use control::{
    AlertView, EngineStatusView, HostKind, LoginAccount, LoginStateView, MessageSegment,
    MessageView, OutboxConfig, OutboxView,
};
use maud::{Markup, PreEscaped, html};

use crate::assets::render_qr_svg;
use crate::view::{
    EngineResult, NavSection, alert_badge, format_account, format_conversation,
    format_conversation_named, format_sender, outbox_badge, session_badge, session_phase,
    summarize_segments,
};
use crate::widgets::{
    action_error, badge, bare_shell, brand_emblem, card, card_with_action, load_error, page_shell,
};

pub fn render_auth(failed: bool) -> Markup {
    let body = html! {
        section class="auth-card" {
            div class="auth-header" {
                (brand_emblem())
                h1 { "Cymothoa 控制台" }
                p { "输入访问口令以进入协议管理界面" }
            }
            @if failed {
                p class="alert-error" { "口令校验失败。" }
            }
            form method="post" action="/login/auth" {
                div class="form-row" {
                    label for="password" { "访问口令" }
                    input id="password" name="password" type="password" autocomplete="current-password" required autofocus;
                }
                button type="submit" style="width:100%" { "进入控制台" }
            }
        }
    };
    bare_shell("认证", body)
}

pub fn render_overview(
    status: &EngineResult<EngineStatusView>,
    login: &EngineResult<LoginStateView>,
) -> Markup {
    let content = html! {
        div id="sse-overview" data-sse-refresh="1" {
            @match (status, login) {
                (Ok(status), Ok(login)) => {
                    (render_overview_hero(status, login))
                    (render_overview_metrics(status))
                }
                (Err(reason), _) | (_, Err(reason)) => (load_error(reason)),
            }
            (render_overview_shortcuts())
        }
    };
    page_shell("总览", NavSection::Overview, content, html! {})
}

fn render_overview_hero(status: &EngineStatusView, login: &LoginStateView) -> Markup {
    let state_badge = session_badge(session_phase(login));
    let account = format_account(status.self_uin.or(login.uin), &login.nickname);
    let initial = account_initial(&login.nickname, status.self_uin.or(login.uin));
    html! {
        section class="hero-card" {
            div class="hero-identity" {
                div class="avatar-circle" { (initial) }
                div {
                    div class="hero-title" {
                        span { (account) }
                        (badge(&state_badge))
                    }
                    div class="hero-meta" {
                        "进程外 Rust 引擎 · 官方高层 N-API 桥接 · v" (control::VERSION)
                    }
                }
            }
            div class="hero-links" {
                a href="/messages" class="btn secondary" { "查看消息流" }
                a href="/network" class="btn secondary" { "网络适配器" }
                a href="/debug" class="btn" { "打开调试器" }
            }
        }
    }
}

fn render_overview_metrics(status: &EngineStatusView) -> Markup {
    let alert_cls = if status.unacked_alerts > 0 {
        "value value-warn"
    } else {
        "value"
    };
    html! {
        div class="grid" style="margin-bottom: 18px" {
            div class="metric" {
                div class="label" { "已持久化消息" }
                div class="value" { (status.message_count) }
            }
            div class="metric" {
                div class="label" { "待发送队列" }
                div class="value" { (status.pending_outbox) }
            }
            div class="metric" {
                div class="label" { "未确认告警" }
                div class=(alert_cls) { (status.unacked_alerts) }
            }
            div class="metric" {
                div class="label" { "未解析身份丢弃" }
                div class="value" { (status.dropped_unresolved) }
            }
        }
    }
}

fn render_overview_shortcuts() -> Markup {
    const TILES: [(&str, &str, &str, &str); 4] = [
        (
            "/network",
            "多适配器热重载",
            "在线管理 HTTP、正向/反向 WS 与 HTTP POST，修改即时生效。",
            "<circle cx='12' cy='5' r='3'/><circle cx='5' cy='19' r='3'/><circle cx='19' cy='19' r='3'/><line x1='10.5' y1='7.5' x2='6.5' y2='16.5'/><line x1='13.5' y1='7.5' x2='17.5' y2='16.5'/>",
        ),
        (
            "/debug",
            "OneBot 动作调试",
            "内建常用动作模板、JSON 响应检视与实时 SSE 事件终端。",
            "<polyline points='4 17 10 11 4 5'/><line x1='12' y1='19' x2='20' y2='19'/>",
        ),
        (
            "/outbox",
            "发件箱限速队列",
            "按会话粒度控制发送间隔，查看送达回执与失败原因。",
            "<line x1='22' y1='2' x2='11' y2='13'/><polygon points='22 2 15 22 11 13 2 9 22 2'/>",
        ),
        (
            "/screen",
            "宿主虚拟屏与接管",
            "默认只读监控，遇到验证码弹窗时可切换人工接管。",
            "<rect x='2' y='3' width='20' height='14' rx='2'/><line x1='8' y1='21' x2='16' y2='21'/><line x1='12' y1='17' x2='12' y2='21'/>",
        ),
    ];
    html! {
        div class="quick-grid" {
            @for (href, title, desc, icon) in TILES {
                a href=(href) class="quick-tile" {
                    div class="quick-tile-head" {
                        span class="tile-icon" aria-hidden="true" {
                            svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" {
                                (PreEscaped(icon))
                            }
                        }
                        span class="quick-tile-title" { (title) }
                    }
                    div class="quick-tile-desc" { (desc) }
                }
            }
        }
    }
}

fn account_initial(nickname: &str, uin: Option<u64>) -> String {
    if let Some(ch) = nickname.chars().find(|c| !c.is_whitespace()) {
        return ch.to_string();
    }
    uin.map_or_else(
        || "C".into(),
        |id| id.to_string().chars().next().unwrap_or('C').to_string(),
    )
}

pub fn render_login(
    login: &EngineResult<LoginStateView>,
    accounts: &EngineResult<Vec<LoginAccount>>,
    host: HostKind,
    failure: Option<&str>,
) -> Markup {
    let content = html! {
        @if let Some(reason) = failure {
            (action_error(reason))
        }
        div id="sse-login" data-sse-refresh="1" class="grid-2" {
            @match login {
                Ok(login) => (render_qr_card(login, host)),
                Err(reason) => (card("扫码登录", load_error(reason))),
            }
            (render_quick_login_card(accounts))
        }
    };
    page_shell("会话登录", NavSection::Login, content, refresh_qr_modal())
}

fn render_qr_card(login: &LoginStateView, host: HostKind) -> Markup {
    let status = session_badge(session_phase(login));
    let qr_svg = login.qr_url.as_deref().and_then(render_qr_svg);
    let has_qr = qr_svg.is_some() || login.qr_png.is_some();
    card_with_action(
        "扫码登录",
        badge(&status),
        html! {
            @if let Some(tips) = &login.offline_tips {
                p class="alert-error" { "离线提示：" (tips) }
            }
            div class="qr-stage" {
                p class="muted" style="margin:0" { (format_account(login.uin, &login.nickname)) }
                @if let Some(svg) = qr_svg {
                    div class="qr-box" { (PreEscaped(svg)) }
                } @else if let Some(png) = &login.qr_png {
                    div class="qr-box" { img src=(qr_png_data_uri(png)) alt="登录二维码"; }
                } @else {
                    div class="empty-state" style="width:100%;margin:14px 0" { (qr_empty_hint(host)) }
                }
                @if login.scanned {
                    p class="alert-ok" { "二维码已扫描，等待移动端确认。" }
                }
                @if let Some(url) = &login.qr_url {
                    p class="qr-url muted" { code { (url) } }
                }
                @if has_qr {
                    button type="button" onclick="document.getElementById('refresh-qr-dialog').showModal()" {
                        "重新获取二维码"
                    }
                } @else {
                    form method="post" action="/login/refresh-qr" {
                        button type="submit" { "获取二维码" }
                    }
                }
                @if host == HostKind::Watch {
                    p class="muted" { "获取二维码即表示同意手表 QQ 的隐私政策。" }
                }
            }
        },
    )
}

fn qr_png_data_uri(base64_png: &str) -> String {
    format!("data:image/png;base64,{base64_png}")
}

fn render_quick_login_card(accounts: &EngineResult<Vec<LoginAccount>>) -> Markup {
    card(
        "本地快捷登录",
        html! {
            @match accounts {
                Ok(accounts) => (render_accounts_table(accounts)),
                Err(reason) => (load_error(reason)),
            }
        },
    )
}

fn render_accounts_table(accounts: &[LoginAccount]) -> Markup {
    html! {
        @if accounts.is_empty() {
            div class="empty-state" { "暂无可用本地历史账号。" }
        } @else {
            div class="table-wrap" {
                table {
                    thead { tr { th { "账号" } th { "昵称" } th { "支持状态" } th { "操作" } } }
                    tbody {
                        @for acc in accounts {
                            tr {
                                td class="mono" { (acc.uin) }
                                td { (acc.nickname) }
                                td {
                                    span class=(if acc.quick_login { "badge badge-ok" } else { "badge badge-info" }) {
                                        (if acc.quick_login { "支持" } else { "不支持" })
                                    }
                                }
                                td {
                                    @if acc.quick_login {
                                        form method="post" action="/login/quick" {
                                            input type="hidden" name="uin" value=(acc.uin);
                                            button type="submit" class="btn-sm" { "快捷登录" }
                                        }
                                    } @else {
                                        span class="muted" { "-" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn qr_empty_hint(host: HostKind) -> Markup {
    match host {
        HostKind::Desktop => html! { "暂无可用二维码，会话已登录或等待拉取。" },
        HostKind::Watch => html! { "暂无可用二维码，会话已登录或尚未获取。" },
    }
}

fn refresh_qr_modal() -> Markup {
    html! {
        dialog id="refresh-qr-dialog" {
            h3 { "重新获取登录二维码" }
            form method="post" action="/login/refresh-qr" {
                p class="muted" { "确认向宿主请求新的登录二维码，旧二维码将失效。" }
                div class="dialog-actions" {
                    button type="button" class="secondary" onclick="this.closest('dialog').close()" { "取消" }
                    button type="submit" { "确认刷新" }
                }
            }
        }
    }
}

pub fn render_messages(
    messages: &EngineResult<Vec<MessageView>>,
    filter_key: Option<&str>,
    next_cursor: Option<i32>,
    conv_options: &[(String, String)],
) -> Markup {
    let selected = filter_key.unwrap_or("");
    let content = html! {
        (card("会话筛选", html! {
            form method="get" action="/messages" class="toolbar" style="margin-bottom:0" {
                select name="conv" {
                    option value="" selected[selected.is_empty()] { "全部会话" }
                    @for (key, label) in conv_options {
                        option value=(key) selected[key == selected] { (label) }
                    }
                }
                button type="submit" { "应用筛选" }
                @if !selected.is_empty() {
                    a href="/messages" class="btn secondary" { "重置" }
                }
            }
        }))
        div id="sse-messages" data-sse-refresh="1" {
            @match messages {
                Ok(messages) => (card_with_action(
                    "最近消息",
                    render_page_position(messages.len(), selected, next_cursor),
                    render_messages_table(messages),
                )),
                Err(reason) => (card("最近消息", load_error(reason))),
            }
        }
    };
    page_shell(
        "消息流",
        NavSection::Messages,
        content,
        media_preview_modal(),
    )
}

fn render_page_position(count: usize, selected: &str, next_cursor: Option<i32>) -> Markup {
    html! {
        div class="toolbar" style="margin-bottom:0" {
            span class="muted mono" { (count) " 条" }
            @if let Some(before) = next_cursor {
                @let next_href = if selected.is_empty() {
                    format!("/messages?before={before}")
                } else {
                    format!("/messages?conv={selected}&before={before}")
                };
                a href=(next_href) class="btn secondary btn-sm" { "更早消息 →" }
            }
        }
    }
}

fn render_messages_table(messages: &[MessageView]) -> Markup {
    html! {
        @if messages.is_empty() {
            div class="empty-state" { "暂无已记录消息。" }
        } @else {
            div class="table-wrap" {
                table {
                    thead {
                        tr { th { "ID" } th { "会话" } th { "发送者" } th { "内容摘要" } th { "状态" } }
                    }
                    tbody {
                        @for m in messages {
                            tr {
                                td class="mono muted" { "#" (m.onebot_id) }
                                td { (format_conversation_named(m.conversation, &m.peer_name)) }
                                td { (format_sender(m.sender_uin, &m.sender_name, m.sender_card.as_deref())) }
                                td class="msg-text" {
                                    (summarize_segments(&m.segments))
                                    (render_image_previews(m))
                                }
                                td {
                                    @if m.recalled {
                                        span class="badge badge-warn" { "已撤回" }
                                    } @else {
                                        span class="badge badge-ok" { "正常" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn render_image_previews(m: &MessageView) -> Markup {
    let urls: Vec<String> = m
        .segments
        .iter()
        .filter_map(|seg| match seg {
            MessageSegment::Image { element_id, .. } if !element_id.is_empty() => {
                Some(format!("/media/{}/{}", m.native_msg_id, element_id))
            }
            _ => None,
        })
        .collect();
    html! {
        @for url in urls {
            " "
            button type="button" class="secondary btn-sm" data-preview-url=(url) {
                "预览图片"
            }
        }
    }
}

fn media_preview_modal() -> Markup {
    html! {
        dialog id="media-preview-dialog" {
            h3 { "媒体原图预览" }
            img id="media-preview-img" class="media-preview-img" alt="媒体预览";
            div class="dialog-actions" {
                button type="button" class="secondary" onclick="this.closest('dialog').close()" { "关闭" }
            }
        }
    }
}

pub fn render_outbox(
    jobs: &EngineResult<Vec<OutboxView>>,
    cfg: &OutboxConfig,
    failure: Option<&str>,
) -> Markup {
    let content = html! {
        @if let Some(reason) = failure {
            (action_error(reason))
        }
        (card("发件箱限速参数", html! {
            p class="muted" { "修改立即生效且仅在引擎本次运行期间有效，引擎重启后恢复为配置文件中的取值。" }
            form method="post" action="/outbox/config" class="inline-form" {
                div class="form-row" style="margin-bottom:0" {
                    label for="min_interval_ms" { "同会话最小间隔（毫秒）" }
                    input id="min_interval_ms" name="min_interval_ms" type="number" min="0" value=(cfg.min_interval_ms);
                }
                div class="form-row" style="margin-bottom:0" {
                    label for="max_queue_len" { "队列容量上限" }
                    input id="max_queue_len" name="max_queue_len" type="number" min="1" value=(cfg.max_queue_len);
                }
                div class="form-row" style="margin-bottom:0" {
                    label for="send_timeout_ms" { "单条发送超时（毫秒）" }
                    input id="send_timeout_ms" name="send_timeout_ms" type="number" min="1000" value=(cfg.send_timeout_ms);
                }
                button type="submit" { "更新参数" }
            }
        }))
        div id="sse-outbox" data-sse-refresh="1" {
            (card("发件箱队列", html! {
                @match jobs {
                    Ok(jobs) => (render_outbox_table(jobs)),
                    Err(reason) => (load_error(reason)),
                }
            }))
        }
    };
    page_shell("发件箱", NavSection::Outbox, content, html! {})
}

fn render_outbox_table(jobs: &[OutboxView]) -> Markup {
    html! {
        @if jobs.is_empty() {
            div class="empty-state" { "暂无发件记录。" }
        } @else {
            div class="table-wrap" {
                table {
                    thead {
                        tr { th { "任务 ID" } th { "目标会话" } th { "状态" } th { "消息 ID" } th { "错误信息" } }
                    }
                    tbody {
                        @for job in jobs {
                            tr {
                                td class="mono muted" { "#" (job.job_id) }
                                td { code { (format_conversation(job.conversation)) } }
                                td { (badge(&outbox_badge(job.status))) }
                                td class="mono" { (job.onebot_id.map_or_else(|| "-".into(), |id| id.to_string())) }
                                td class="muted" { (job.error.as_deref().unwrap_or("-")) }
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn render_alerts(alerts: &EngineResult<Vec<AlertView>>, failure: Option<&str>) -> Markup {
    let content = html! {
        @if let Some(reason) = failure {
            (action_error(reason))
        }
        div id="sse-alerts" data-sse-refresh="1" {
            (card("持久化告警", html! {
                @match alerts {
                    Ok(alerts) => (render_alerts_table(alerts)),
                    Err(reason) => (load_error(reason)),
                }
            }))
        }
    };
    page_shell("告警中心", NavSection::Alerts, content, html! {})
}

fn render_alerts_table(alerts: &[AlertView]) -> Markup {
    html! {
        @if alerts.is_empty() {
            div class="empty-state" { "暂无告警记录，当前运行正常。" }
        } @else {
            div class="table-wrap" {
                table {
                    thead {
                        tr { th { "ID" } th { "时间" } th { "级别" } th { "键" } th { "说明" } th { "操作" } }
                    }
                    tbody {
                        @for a in alerts {
                            tr {
                                td class="mono muted" { "#" (a.alert_id) }
                                td { time data-ms=(a.created_ms) { "—" } }
                                td { (badge(&alert_badge(a.severity))) }
                                td { code { (a.key) } }
                                td { (a.message) }
                                td { (render_alert_action(a)) }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn render_alert_action(a: &AlertView) -> Markup {
    html! {
        @if a.acked {
            span class="muted" { "已确认" }
        } @else {
            form method="post" action=(format!("/alerts/{}/ack", a.alert_id)) {
                button type="submit" class="btn-sm" { "确认" }
            }
        }
    }
}

use control::{AdapterConfig, AdapterRuntimeStatus};
use maud::{Markup, html};

use crate::view::{NavSection, SwitchTo, adapter_badge};
use crate::widgets::{action_error, badge, card, page_shell_with_header};

pub fn render_network(
    statuses: &[AdapterRuntimeStatus],
    adapters: &[AdapterConfig],
    flash_err: Option<&str>,
    flash_ok: Option<&str>,
) -> Markup {
    let running_count = statuses.iter().filter(|s| s.running).count();
    let error_total: u64 = statuses.iter().map(|s| s.error_count).sum();
    let actions = html! {
        button type="button" data-adapter="{}" { "+ 新增 / 更新适配器" }
    };
    let content = html! {
        @if let Some(err) = flash_err {
            (action_error(err))
        }
        @if let Some(ok) = flash_ok {
            p class="alert-ok" { "配置已热更新并原子落盘（" (ok) "），无需重启宿主进程。" }
        }
        div class="grid" style="margin-bottom: 18px" {
            div class="metric" {
                div class="label" { "已配置适配器" }
                div class="value" { (statuses.len()) }
            }
            div class="metric" {
                div class="label" { "运行中" }
                div class="value" { (running_count) }
            }
            div class="metric" {
                div class="label" { "累计传输错误" }
                div class="value" { (error_total) }
            }
        }
        (card("OneBot v11 适配器列表", render_adapter_table(statuses, adapters)))
    };
    page_shell_with_header(
        "网络适配器",
        "多传输适配器配置、运行态监控与零重启热重载",
        actions,
        NavSection::Network,
        content,
        add_adapter_modal(),
    )
}

fn render_adapter_table(statuses: &[AdapterRuntimeStatus], adapters: &[AdapterConfig]) -> Markup {
    html! {
        @if statuses.is_empty() {
            div class="empty-state" { "暂无已配置的 OneBot 适配器，点击右上角按钮即可在线添加。" }
        } @else {
            div class="table-wrap" {
                table {
                    thead {
                        tr {
                            th { "名称" }
                            th { "协议类型" }
                            th { "监听 / 目标端点" }
                            th { "格式 · 角色" }
                            th { "运行状态" }
                            th { "错误" }
                            th { "操作" }
                        }
                    }
                    tbody {
                        @for st in statuses {
                            (render_adapter_row(st, adapters.iter().find(|a| a.name == st.name)))
                        }
                    }
                }
            }
        }
    }
}

fn render_adapter_row(st: &AdapterRuntimeStatus, config: Option<&AdapterConfig>) -> Markup {
    let token = config.map(|a| a.token.as_str()).filter(|t| !t.is_empty());
    let form_values = config.and_then(|a| serde_json::to_string(a).ok());
    let st_badge = adapter_badge(st.enabled, st.running, st.last_error.is_some());
    let kind_cls = format!("kind-pill kind-{}", st.kind.as_str());
    html! {
        tr {
            td { strong { (st.name) } }
            td { span class=(kind_cls) { (st.kind.as_str()) } }
            td {
                code { (st.endpoint) }
                " "
                button type="button" class="secondary btn-sm" data-copy=(st.endpoint) { "复制" }
                @if let Some(token) = token {
                    " "
                    button type="button" class="secondary btn-sm" data-copy=(token) { "复制令牌" }
                }
            }
            td class="muted" { (format!("{:?} · {}", st.format, st.role.header_value())) }
            td { (badge(&st_badge)) }
            td {
                span class="mono" { (st.error_count) }
                @if let Some(err) = &st.last_error {
                    div class="muted" { (err) }
                }
            }
            td {
                @if let Some(values) = form_values {
                    button type="button" class="secondary btn-sm" data-adapter=(values) { "编辑" }
                    " "
                }
                form method="post" action="/network/adapters/toggle" style="display:inline" {
                    input type="hidden" name="name" value=(st.name);
                    input type="hidden" name="switch" value=(SwitchTo::opposite_of(st.enabled).as_str());
                    button type="submit" class="secondary btn-sm" {
                        (if st.enabled { "停用" } else { "启用" })
                    }
                }
                " "
                form method="post" action="/network/adapters/delete" style="display:inline" {
                    input type="hidden" name="name" value=(st.name);
                    button type="submit" class="btn-danger btn-sm" { "删除" }
                }
            }
        }
    }
}

fn add_adapter_modal() -> Markup {
    html! {
        dialog id="add-adapter-dialog" {
            h3 { "新增或覆盖 OneBot 适配器" }
            form method="post" action="/network/adapters/add" {
                div class="form-grid" {
                    (adapter_endpoint_fields())
                    (adapter_protocol_fields())
                }
                div class="dialog-actions" {
                    button type="button" class="secondary" onclick="this.closest('dialog').close()" { "取消" }
                    button type="submit" { "保存并热重载" }
                }
            }
        }
    }
}

fn adapter_endpoint_fields() -> Markup {
    html! {
        div class="form-row" {
            label for="ad_name" { "名称（同名将覆盖）" }
            input id="ad_name" name="name" type="text" required placeholder="例如 ws-main";
        }
        div class="form-row" {
            label for="ad_kind" { "协议类型" }
            select id="ad_kind" name="kind" {
                option value="http_server" { "HTTP 服务端 (http_server)" }
                option value="ws_server" { "正向 WS 服务端 (ws_server)" }
                option value="ws_client" { "反向 WS 客户端 (ws_client)" }
                option value="http_post" { "HTTP POST 上报 (http_post)" }
            }
        }
        div class="form-row" data-field-server="1" {
            label for="ad_host" { "监听地址" }
            input id="ad_host" name="host" type="text" value="127.0.0.1";
        }
        div class="form-row" data-field-server="1" {
            label for="ad_port" { "监听端口" }
            input id="ad_port" name="port" type="number" min="0" max="65535" value="5700";
        }
        div class="form-row span-2" data-field-client="1" {
            label for="ad_url" { "目标 URL（ws:// 或 http://）" }
            input id="ad_url" name="url" type="text" placeholder="ws://127.0.0.1:8080/onebot/v11/ws";
        }
    }
}

fn adapter_protocol_fields() -> Markup {
    html! {
        div class="form-row" {
            label for="ad_token" { "访问令牌 Token" }
            input id="ad_token" name="token" type="text" placeholder="可选";
        }
        div class="form-row" {
            label for="ad_secret" { "HTTP POST 签名密钥" }
            input id="ad_secret" name="post_secret" type="text" placeholder="可选";
        }
        div class="form-row" {
            label for="ad_format" { "消息格式" }
            select id="ad_format" name="format" {
                option value="array" { "Array（消息段数组）" }
                option value="string" { "String（CQ 码字符串）" }
            }
        }
        div class="form-row" {
            label for="ad_role" { "WS 角色（X-Client-Role）" }
            select id="ad_role" name="role" {
                option value="universal" { "Universal" }
                option value="api" { "API" }
                option value="event" { "Event" }
            }
        }
        div class="form-row" {
            label for="ad_hb" { "心跳间隔（毫秒，>= 1000）" }
            input id="ad_hb" name="heartbeat_ms" type="number" min="1000" required value="15000";
        }
        div class="form-row" {
            label for="ad_rc" { "重连间隔（毫秒，>= 500）" }
            input id="ad_rc" name="reconnect_ms" type="number" min="500" required value="2000";
        }
        div class="form-row span-2" {
            label class="checkbox-row" for="ad_self" {
                input id="ad_self" name="report_self" type="checkbox" value="1";
                span { "上报自身发送消息（message_sent）" }
            }
        }
    }
}

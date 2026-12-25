use control::CymothoaConfig;
use maud::{Markup, html};

use crate::screen::{ScreenTarget, max_text_chars};
use crate::view::{EngineResult, NavSection, SwitchTo};
use crate::widgets::{card, card_with_action, page_shell, page_shell_with_header};

const COMMON_ACTIONS: [&str; 12] = [
    "get_version_info",
    "get_login_info",
    "get_status",
    "get_friend_list",
    "get_group_list",
    "get_group_msg_history",
    "get_group_file_system_info",
    "get_group_root_files",
    "get_essence_msg_list",
    "get_cookies",
    "get_csrf_token",
    "send_group_msg",
];

const QUICK_PRESETS: [(&str, &str); 5] = [
    ("get_login_info", "{}"),
    ("get_group_list", "{}"),
    ("get_friends_with_category", "{}"),
    ("get_cookies", "{}"),
    ("get_online_clients", "{}"),
];

pub fn render_debug(
    send_result: Option<&EngineResult<String>>,
    action_name: Option<&str>,
    action_params: Option<&str>,
    action_result: Option<&str>,
) -> Markup {
    let selected = action_name.unwrap_or("get_version_info");
    let params_val = action_params.unwrap_or("{}");
    let content = html! {
        div class="grid-2" {
            div { (render_action_debugger_card(selected, params_val, action_result)) }
            div {
                (render_quick_send_card(send_result))
                (render_sse_monitor_card())
            }
        }
    };
    page_shell("接口调试", NavSection::Debug, content, html! {})
}

fn render_sse_monitor_card() -> Markup {
    card_with_action(
        "实时 SSE 事件流",
        html! {
            div class="toolbar" style="margin-bottom:0" {
                button type="button" id="sse-pause-btn" class="secondary btn-sm" { "暂停监听" }
                button type="button" id="sse-clear-btn" class="secondary btn-sm" { "清空" }
            }
        },
        html! {
            div class="terminal" {
                div class="terminal-bar" {
                    span class="mono" { "SSE · /events/stream" }
                }
                pre id="debug-sse-stream" class="logs" style="max-height:360px" { "等待事件到达..." }
            }
        },
    )
}

fn render_quick_send_card(result: Option<&EngineResult<String>>) -> Markup {
    card(
        "快捷发送测试消息",
        html! {
            @match result {
                Some(Ok(receipt)) => p class="alert-ok" { "执行结果：" code { (receipt) } },
                Some(Err(reason)) => p class="alert-error" { "发送失败：" code { (reason) } },
                None => {}
            }
            form method="post" action="/debug/send" {
                div class="form-grid" {
                    div class="form-row" {
                        label for="target_type" { "目标类型" }
                        select id="target_type" name="target_type" {
                            option value="group" { "群聊" }
                            option value="private" { "私聊" }
                        }
                    }
                    div class="form-row" {
                        label for="target_id" { "群号或账号" }
                        input id="target_id" name="target_id" type="text" placeholder="例如 123456789" required;
                    }
                }
                div class="form-row" {
                    label for="text" { "文本内容" }
                    input id="text" name="text" type="text" placeholder="输入测试文本" required;
                }
                button type="submit" { "发送消息" }
            }
        },
    )
}

fn render_action_debugger_card(
    selected: &str,
    params_val: &str,
    action_result: Option<&str>,
) -> Markup {
    let custom_name = (!COMMON_ACTIONS.contains(&selected)).then_some(selected);
    card(
        "OneBot 动作 JSON 调试器",
        html! {
            div class="preset-bar" {
                @for (act, payload) in QUICK_PRESETS {
                    button type="button" class="preset-chip" data-preset-action=(act) data-preset-params=(payload) {
                        (act)
                    }
                }
            }
            form method="post" action="/debug/action" {
                div class="form-grid" {
                    div class="form-row" {
                        label for="action" { "常用动作" }
                        select id="action" name="action" {
                            @for act in COMMON_ACTIONS {
                                option value=(act) selected[act == selected] { (act) }
                            }
                        }
                    }
                    div class="form-row" {
                        label for="custom_action" { "任意动作名（优先于下拉）" }
                        input id="custom_action" name="custom_action" type="text" value=[custom_name] placeholder="例如 get_stranger_info";
                    }
                }
                div class="form-row" {
                    label for="params_json" { "JSON 参数" }
                    textarea id="params_json" name="params_json" rows="5" { (params_val) }
                }
                button type="submit" { "执行动作" }
            }
            @if let Some(out) = action_result {
                h3 { "响应体" }
                div class="terminal" {
                    div class="terminal-bar" {
                        span class="mono" { "JSON Response" }
                    }
                    pre class="logs" { (out) }
                }
            }
        },
    )
}

pub fn render_screen(
    target: ScreenTarget<'_>,
    takeover_enabled: bool,
    flash_code: Option<&str>,
) -> Markup {
    let status_text = if takeover_enabled {
        "人工接管中（可在画面上直接点击、拖动、滚动与键入，完成后结束接管）"
    } else {
        "只读模式（零输入干扰）"
    };
    let header_actions = html! {
        (render_takeover_switch(takeover_enabled))
        a href="/screen" class="btn secondary" { "刷新画面" }
    };
    let img_cls = if takeover_enabled {
        "screen-img interactive"
    } else {
        "screen-img"
    };
    let content = html! {
        (card_with_action(
            "宿主屏幕视图",
            html! {
                span class=(if takeover_enabled { "badge badge-warn" } else { "badge badge-ok" }) {
                    (status_text)
                }
            },
            html! {
                @if let Some(code) = flash_code {
                    (render_screen_flash(code))
                }
                div class="screen-frame" {
                    img id="live-screen-img" class=(img_cls) src="/screen/live"
                        data-still="/screen.png" data-takeover=(u8::from(takeover_enabled))
                        tabindex="0" draggable="false" alt="当前环境不可抓取屏幕";
                }
                p id="screen-status" class="muted" { "实时画面" }
            },
        ))
        @if takeover_enabled {
            (render_takeover_controls(max_text_chars(target)))
        }
    };
    page_shell_with_header(
        "宿主屏幕",
        "只读虚拟屏画面查看与按需验证码接管",
        header_actions,
        NavSection::Screen,
        content,
        html! {},
    )
}

fn render_takeover_switch(enabled: bool) -> Markup {
    html! {
        form method="post" action="/screen/takeover" style="display:inline" {
            input type="hidden" name="switch" value=(SwitchTo::opposite_of(enabled).as_str());
            button type="submit" class=(if enabled { "btn-danger" } else { "secondary" }) {
                (if enabled { "结束接管" } else { "开始接管" })
            }
        }
    }
}

fn render_screen_flash(code: &str) -> Markup {
    let (class, text) = match code {
        "sent" => ("alert-ok", "输入已发送至宿主。"),
        "failed" => ("alert-error", "宿主未能执行该输入。"),
        "takeover" => ("alert-ok", "人工接管已开始。"),
        "readonly" => ("alert-ok", "人工接管已结束，当前为只读模式。"),
        _ => return html! {},
    };
    html! {
        p class=(class) { (text) }
    }
}

const QUICK_KEYS: [(&str, &str); 3] = [
    ("Return", "回车"),
    ("BackSpace", "退格"),
    ("Escape", "返回 / Esc"),
];

fn render_takeover_controls(max_text: usize) -> Markup {
    card(
        "输入转发",
        html! {
            p class="muted" {
                "中文等需要输入法的文本请通过文本框发送，单次最多 " (max_text)
                " 个字符；手表宿主仅支持 ASCII 字母、数字与常用符号。"
            }
            form method="post" action="/screen/input" class="toolbar" data-screen-keys {
                input type="hidden" name="kind" value="key";
                @for (key, label) in QUICK_KEYS {
                    button type="submit" name="key" value=(key) class="secondary" { (label) }
                }
            }
            form method="post" action="/screen/input" class="toolbar" data-screen-text {
                input type="hidden" name="kind" value="text";
                input name="text" type="text" maxlength=(max_text) placeholder="待输入文本" required;
                button type="submit" { "发送文本" }
            }
            form method="post" action="/screen/input" class="toolbar" {
                input type="hidden" name="kind" value="click";
                input id="takeover-x" name="x" type="number" min="0" placeholder="X 坐标" required;
                input id="takeover-y" name="y" type="number" min="0" placeholder="Y 坐标" required;
                button type="submit" { "发送点击" }
            }
            form method="post" action="/screen/input" class="toolbar" style="margin-bottom:0" {
                input type="hidden" name="kind" value="key";
                input name="key" type="text" placeholder="按键名（如 Return / Escape）" required;
                button type="submit" { "发送按键" }
            }
        },
    )
}

pub fn render_logs(lines: &[String]) -> Markup {
    let body = if lines.is_empty() {
        html! { div class="empty-state" { "暂无运行日志。" } }
    } else {
        let joined = lines.join("\n");
        html! {
            div class="terminal" {
                div class="terminal-bar" {
                    span class="mono" { "supervisor · engine · host" }
                    span class="mono" { (lines.len()) " 行" }
                }
                pre id="runtime-logs-pre" class="logs" { (joined) }
            }
        }
    };
    let content = html! {
        (card_with_action(
            "近期运行日志",
            html! {
                input id="log-filter-input" class="log-filter" type="text" placeholder="按关键字过滤日志...";
            },
            html! {
                div id="sse-logs" data-sse-refresh="1" { (body) }
            },
        ))
    };
    page_shell("运行日志", NavSection::Logs, content, html! {})
}

pub fn render_system(cfg: &CymothoaConfig) -> Markup {
    let content = html! {
        (card("运行环境参数", html! {
            div class="table-wrap" {
                table class="kv-table" {
                    tbody {
                        tr { th { "版本" } td class="mono" { "v" (control::VERSION) } }
                        tr { th { "数据目录" } td { code { (cfg.data_dir.display()) } } }
                        tr { th { "入口槽位" } td { code { (cfg.loader.slot) } } }
                        tr { th { "宿主程序" } td { code { (cfg.host.bin.display()) } } }
                        tr { th { "显示端口" } td { code { (cfg.host.display) } } }
                        tr { th { "单文件上限（字节）" } td class="mono" { (cfg.media.max_file_bytes) } }
                    }
                }
            }
        }))
        (card_with_action(
            "只读屏幕快照",
            html! { a href="/screen" class="btn secondary btn-sm" { "前往屏幕页" } },
            html! {
                div class="screen-frame" {
                    img class="screen-img" src="/screen.png" alt="当前环境不可抓取屏幕";
                }
            },
        ))
    };
    page_shell("系统环境", NavSection::System, content, html! {})
}

use maud::{DOCTYPE, Markup, PreEscaped, html};

use crate::view::{NavSection, StatusBadge};

struct NavItem {
    section: NavSection,
    href: &'static str,
    label: &'static str,
    icon: &'static str,
}

const CORE_NAV: [NavItem; 4] = [
    NavItem {
        section: NavSection::Overview,
        href: "/",
        label: "总览",
        icon: "<rect x='3' y='3' width='7' height='9' rx='1.5'/><rect x='14' y='3' width='7' height='5' rx='1.5'/><rect x='14' y='12' width='7' height='9' rx='1.5'/><rect x='3' y='16' width='7' height='5' rx='1.5'/>",
    },
    NavItem {
        section: NavSection::Login,
        href: "/login",
        label: "会话登录",
        icon: "<path d='M15 3h4a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2h-4'/><polyline points='10 17 15 12 10 7'/><line x1='15' y1='12' x2='3' y2='12'/>",
    },
    NavItem {
        section: NavSection::Messages,
        href: "/messages",
        label: "消息流",
        icon: "<path d='M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z'/>",
    },
    NavItem {
        section: NavSection::Outbox,
        href: "/outbox",
        label: "发件箱",
        icon: "<line x1='22' y1='2' x2='11' y2='13'/><polygon points='22 2 15 22 11 13 2 9 22 2'/>",
    },
];

const PROTO_NAV: [NavItem; 2] = [
    NavItem {
        section: NavSection::Network,
        href: "/network",
        label: "网络适配器",
        icon: "<circle cx='12' cy='5' r='3'/><circle cx='5' cy='19' r='3'/><circle cx='19' cy='19' r='3'/><line x1='10.5' y1='7.5' x2='6.5' y2='16.5'/><line x1='13.5' y1='7.5' x2='17.5' y2='16.5'/>",
    },
    NavItem {
        section: NavSection::Debug,
        href: "/debug",
        label: "接口调试",
        icon: "<polyline points='4 17 10 11 4 5'/><line x1='12' y1='19' x2='20' y2='19'/>",
    },
];

const OPS_NAV: [NavItem; 4] = [
    NavItem {
        section: NavSection::Alerts,
        href: "/alerts",
        label: "告警中心",
        icon: "<path d='M18 8A6 6 0 0 0 6 8c0 7-3 9-3 9h18s-3-2-3-9'/><path d='M13.73 21a2 2 0 0 1-3.46 0'/>",
    },
    NavItem {
        section: NavSection::Logs,
        href: "/logs",
        label: "运行日志",
        icon: "<path d='M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z'/><polyline points='14 2 14 8 20 8'/><line x1='8' y1='13' x2='16' y2='13'/><line x1='8' y1='17' x2='14' y2='17'/>",
    },
    NavItem {
        section: NavSection::Screen,
        href: "/screen",
        label: "宿主屏幕",
        icon: "<rect x='2' y='3' width='20' height='14' rx='2'/><line x1='8' y1='21' x2='16' y2='21'/><line x1='12' y1='17' x2='12' y2='21'/>",
    },
    NavItem {
        section: NavSection::System,
        href: "/system",
        label: "系统环境",
        icon: "<circle cx='12' cy='12' r='3'/><path d='M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09c-.66 0-1.25.4-1.51 1z'/>",
    },
];

pub fn badge(info: &StatusBadge) -> Markup {
    html! {
        span class=(format!("badge {}", info.css_class)) { (info.label) }
    }
}

pub fn brand_emblem() -> Markup {
    html! {
        div class="brand-mark" aria-hidden="true" {
            svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" {
                (PreEscaped("<polygon points='12 2 21 7 21 17 12 22 3 17 3 7 12 2'/><polyline points='7.5 10 12 12.5 16.5 10'/><line x1='12' y1='12.5' x2='12' y2='18'/>"))
            }
        }
    }
}

pub fn card(title: &str, body: Markup) -> Markup {
    card_with_action(title, html! {}, body)
}

pub fn card_with_action(title: &str, header_right: Markup, body: Markup) -> Markup {
    html! {
        section class="card" {
            div class="card-head" {
                h2 { (title) }
                (header_right)
            }
            (body)
        }
    }
}

pub fn action_error(reason: &str) -> Markup {
    html! {
        p class="alert-error" { "操作失败：" code { (reason) } }
    }
}

pub fn load_error(reason: &str) -> Markup {
    html! {
        p class="alert-error" { "数据读取失败：" code { (reason) } }
    }
}

/// Renders the outer sidebar shell keeping modal dialogs outside periodic SSE swap targets.
pub fn page_shell(
    title: &str,
    active: NavSection,
    main_body: Markup,
    modal_root: Markup,
) -> Markup {
    page_shell_with_header(
        title,
        section_subtitle(active),
        html! {},
        active,
        main_body,
        modal_root,
    )
}

const ASSET_VER: &str = "4";
const FAVICON_URI: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'%3E%3Crect width='32' height='32' rx='8' fill='%2318181b'/%3E%3Cpolygon points='16,6 25,11 25,21 16,26 7,21 7,11' fill='none' stroke='%23ffffff' stroke-width='2.2' stroke-linejoin='round'/%3E%3C/svg%3E";
const THEME_INIT_JS: &str = "(function(){try{var t=localStorage.getItem('cym-theme');if(t!=='light'&&t!=='dark'){t=window.matchMedia&&window.matchMedia('(prefers-color-scheme: dark)').matches?'dark':'light';}document.documentElement.setAttribute('data-theme',t);}catch(e){}})();";

fn page_head(title: &str) -> Markup {
    html! {
        head {
            meta charset="utf-8";
            meta name="viewport" content="width=device-width, initial-scale=1";
            title { (title) " · Cymothoa" }
            link rel="icon" type="image/svg+xml" href=(FAVICON_URI);
            script { (PreEscaped(THEME_INIT_JS)) }
            link rel="stylesheet" href=(format!("/assets/app.css?v={ASSET_VER}"));
            script src=(format!("/assets/app.js?v={ASSET_VER}")) defer {}
        }
    }
}

pub fn page_shell_with_header(
    title: &str,
    subtitle: &str,
    header_actions: Markup,
    active: NavSection,
    main_body: Markup,
    modal_root: Markup,
) -> Markup {
    html! {
        (DOCTYPE)
        html lang="zh-CN" {
            (page_head(title))
            body {
                div class="app-shell" {
                    (render_sidebar(active))
                    div class="main-col" {
                        header class="page-header" {
                            div class="page-header-left" {
                                button type="button" id="menu-toggle" class="menu-toggle" { "菜单" }
                                div {
                                    h1 class="page-title" { (title) }
                                    p class="page-sub" { (subtitle) }
                                }
                            }
                            div class="page-actions" { (header_actions) }
                        }
                        main class="content" { (main_body) }
                    }
                }
                div id="modal-root" { (modal_root) }
            }
        }
    }
}

fn render_sidebar(active: NavSection) -> Markup {
    html! {
        aside id="app-sidebar" class="sidebar" {
            a href="/" class="brand" {
                (brand_emblem())
                div class="brand-text" {
                    span class="brand-name" { "Cymothoa" }
                    span class="brand-sub" { "OneBot v11 · v" (control::VERSION) }
                }
            }
            (render_nav_group("核心运行", &CORE_NAV, active))
            (render_nav_group("协议与调试", &PROTO_NAV, active))
            (render_nav_group("运维监控", &OPS_NAV, active))
            div class="sidebar-footer" {
                div class="sse-pill" {
                    span id="sse-conn-dot" class="live-dot pulse" {}
                    span id="sse-conn-text" { "实时事件流连接中" }
                }
                button type="button" id="theme-toggle" class="theme-btn" { "切换外观" }
            }
        }
    }
}

fn render_nav_group(heading: &str, items: &[NavItem], active: NavSection) -> Markup {
    html! {
        div class="nav-group" {
            div class="nav-group-title" { (heading) }
            nav class="nav-list" {
                @for item in items {
                    @let cls = if item.section == active { "nav-link active" } else { "nav-link" };
                    a href=(item.href) class=(cls) {
                        svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" {
                            (PreEscaped(item.icon))
                        }
                        span { (item.label) }
                    }
                }
            }
        }
    }
}

fn section_subtitle(section: NavSection) -> &'static str {
    match section {
        NavSection::Overview => "实时掌握引擎连接态、消息吞吐与核心指标",
        NavSection::Login => "扫码登录与本机快捷登录会话管理",
        NavSection::Messages => "持久化消息流检视、会话筛选与内联媒体预览",
        NavSection::Outbox => "单会话出站限速策略与队列状态",
        NavSection::Network => "多传输适配器配置、运行态监控与零重启热重载",
        NavSection::Debug => "OneBot v11 动作调试器与实时 SSE 事件终端",
        NavSection::Alerts => "持久化运行告警确认与追踪",
        NavSection::Logs => "宿主与引擎近期运行日志实时检索",
        NavSection::Screen => "只读虚拟屏画面查看与按需验证码接管",
        NavSection::System => "运行目录、入口槽位与宿主环境参数",
    }
}

/// Renders a standalone shell for the console password authentication page.
pub fn bare_shell(title: &str, body: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="zh-CN" {
            (page_head(title))
            body {
                div class="auth-wrap" { (body) }
            }
        }
    }
}

//! Slim top bar with brand, live Qdrant status, and account scope controls.

use web_sys::HtmlSelectElement;
use yew::prelude::*;

use crate::auth::{Principal, Scope};
use crate::icons;

#[derive(Properties, PartialEq)]
pub struct NavProps {
    pub qdrant_ready: bool,
    pub loaded: bool,
    pub principal: Principal,
    pub scopes: Vec<Scope>,
    pub scope: Scope,
    pub on_scope_change: Callback<Scope>,
    pub on_logout: Callback<()>,
}

/// Slim top bar: brand, Qdrant state, data scope and account controls.
#[function_component(Nav)]
pub fn nav(props: &NavProps) -> Html {
    let qdrant_class = if !props.loaded {
        "nav-pill is-muted"
    } else if props.qdrant_ready {
        "nav-pill is-online"
    } else {
        "nav-pill is-offline"
    };
    let qdrant_text = if !props.loaded {
        "连接中"
    } else if props.qdrant_ready {
        "Qdrant 在线"
    } else {
        "Qdrant 离线"
    };

    let on_scope = {
        let scopes = props.scopes.clone();
        let on_scope_change = props.on_scope_change.clone();
        Callback::from(move |event: Event| {
            let select: HtmlSelectElement = event.target_unchecked_into();
            let value = select.value();
            if let Some(scope) = scopes
                .iter()
                .find(|scope| scope.option_value() == value)
                .cloned()
            {
                on_scope_change.emit(scope);
            }
        })
    };

    let read_only = !props.principal.can_write(&props.scope);
    let admin = props.principal.is_admin();

    html! {
        <header class="nav">
            <div class="nav-inner">
                <div class="brand" aria-label="Qdrant_Rust Studio 工作台">
                    { icons::logo() }
                    <span class="brand-text">
                        <span class="brand-name">{ "Qdrant_Rust" }</span>
                        <span class="brand-sub">{ "Studio · 工作台" }</span>
                    </span>
                </div>
                <div class="nav-status">
                    <span class={qdrant_class} title="Qdrant gRPC 连接状态">
                        <i class="status-dot"></i>
                        { qdrant_text }
                    </span>
                    <span class="nav-divider" aria-hidden="true"></span>
                    <label class="nav-scope">
                        <span class="nav-scope-label">{ "数据范围" }</span>
                        <select
                            class="nav-scope-select"
                            aria-label="数据范围"
                            value={props.scope.option_value()}
                            onchange={on_scope}
                        >
                            { for props.scopes.iter().map(|scope| html! {
                                <option
                                    value={scope.option_value()}
                                    selected={scope == &props.scope}
                                >
                                    { scope.label() }
                                </option>
                            }) }
                        </select>
                    </label>
                    { if read_only {
                        html! { <span class="nav-readonly" title="公司范围对普通成员为只读">{ "只读" }</span> }
                    } else { Html::default() } }
                    { if admin {
                        html! {
                            <a class="nav-admin-link" href="/admin/" title="打开管理工作台">
                                { "管理后台" }
                            </a>
                        }
                    } else { Html::default() } }
                    <span class="nav-user" title={format!("{} · {}", props.principal.username, props.principal.role_label())}>
                        <span class="nav-avatar">{ props.principal.initials() }</span>
                        <span class="nav-user-copy">
                            <span class="nav-user-name">{ props.principal.username.clone() }</span>
                            <span class="nav-user-role">{ props.principal.role_label() }</span>
                        </span>
                    </span>
                    <button class="nav-logout" type="button" onclick={{
                        let on_logout = props.on_logout.clone();
                        Callback::from(move |_| on_logout.emit(()))
                    }}>
                        { "退出" }
                    </button>
                </div>
            </div>
        </header>
    }
}

//! The mountable dashboard application and its single-page shell.

use gloo_timers::callback::Interval;
use kb_dashboard_types::OverviewResponse;
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;

use crate::api::ApiClient;
use crate::auth::{
    clear_session_token, read_session_token, save_session_token, scope_options, LoginResponse,
    Principal, Scope,
};
use crate::components::auth::LoginScreen;
use crate::components::browser::BrowserSection;
use crate::components::nav::Nav;
use crate::components::overview::OverviewSection;
use crate::components::pipeline::PipelineSection;
use crate::components::workbench::{Category, CategoryNav};

/// Properties of the mountable dashboard application.
#[derive(Properties, PartialEq, Default)]
pub struct DashboardAppProps {
    /// API root including `/api`, for example `http://127.0.0.1:8090/api`.
    ///
    /// When omitted, the app uses the current origin.
    #[prop_or_default]
    pub api_base: Option<String>,
}

#[derive(Clone, PartialEq)]
struct ActiveSession {
    token: String,
    principal: Principal,
    scope: Scope,
}

impl ActiveSession {
    fn workbench_key(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.principal.id,
            self.principal.username,
            self.principal.role.key(),
            self.scope.key()
        )
    }
}

#[derive(Clone, PartialEq)]
enum AuthGate {
    Checking,
    SignedOut,
    SignedIn(ActiveSession),
}

fn initial_auth_gate() -> AuthGate {
    if read_session_token().is_some() {
        AuthGate::Checking
    } else {
        AuthGate::SignedOut
    }
}

/// Complete Qdrant_Rust workbench, ready to mount in any Yew application.
///
/// ```ignore
/// yew::Renderer::<kb_dashboard_ui::DashboardApp>::with_root(root).render();
/// ```
#[function_component(DashboardApp)]
pub fn dashboard_app(props: &DashboardAppProps) -> Html {
    let base_client = use_memo(props.api_base.clone(), |base| match base {
        Some(base) => ApiClient::new(base.clone()),
        None => ApiClient::default(),
    });
    let gate = use_state(initial_auth_gate);
    let notice = use_state(|| None::<String>);

    let expire_session = {
        let gate = gate.clone();
        let notice = notice.clone();
        Callback::from(move |expired_token: String| {
            let matches_current = matches!(
                &*gate,
                AuthGate::SignedIn(session) if session.token == expired_token
            );
            if matches_current {
                clear_session_token();
                gate.set(AuthGate::SignedOut);
                notice.set(Some("登录会话已过期，请重新登录。".to_string()));
            }
        })
    };

    {
        let gate = gate.clone();
        let notice = notice.clone();
        use_effect_with((*base_client).clone(), move |base_client| {
            if let Some(token) = read_session_token() {
                let client = base_client.clone().with_token(token.clone());
                gate.set(AuthGate::Checking);
                spawn_local(async move {
                    match client.me().await {
                        Ok(principal) if principal.is_usable() => {
                            notice.set(None);
                            gate.set(AuthGate::SignedIn(ActiveSession {
                                token,
                                principal,
                                scope: Scope::Personal,
                            }));
                        }
                        Ok(_) => {
                            let _ = client.logout().await;
                            clear_session_token();
                            gate.set(AuthGate::SignedOut);
                            notice.set(Some("该账号已停用或资料无效，请重新登录。".to_string()));
                        }
                        Err(failure) if failure.is_unauthorized() => {
                            clear_session_token();
                            gate.set(AuthGate::SignedOut);
                            notice.set(Some("登录会话已过期，请重新登录。".to_string()));
                        }
                        Err(failure) => {
                            let _ = client.logout().await;
                            clear_session_token();
                            gate.set(AuthGate::SignedOut);
                            notice.set(Some(format!("无法验证登录状态：{}", failure.message)));
                        }
                    }
                });
            } else {
                gate.set(AuthGate::SignedOut);
            }
            || ()
        });
    }

    match &*gate {
        AuthGate::Checking => html! {
            <div class="auth-page">
                <div class="auth-check" role="status" aria-live="polite">
                    <span class="boot-mark"></span>
                    <p class="wb-kicker">{ "Restoring session" }</p>
                    <h1>{ "正在验证登录会话…" }</h1>
                    <p>{ "凭据仅保存在当前标签页中。" }</p>
                </div>
            </div>
        },
        AuthGate::SignedOut => {
            let on_signed_in = {
                let gate = gate.clone();
                let notice = notice.clone();
                Callback::from(move |response: LoginResponse| {
                    if response.token.trim().is_empty() || !response.user.is_usable() {
                        notice.set(Some("登录响应中的账号资料无效。".to_string()));
                        return;
                    }
                    save_session_token(&response.token);
                    notice.set(None);
                    gate.set(AuthGate::SignedIn(ActiveSession {
                        token: response.token,
                        principal: response.user,
                        scope: Scope::Personal,
                    }));
                })
            };
            html! {
                <LoginScreen
                    client={(*base_client).clone()}
                    notice={(*notice).clone()}
                    on_signed_in={on_signed_in}
                />
            }
        }
        AuthGate::SignedIn(session) => {
            let scopes = scope_options(&session.principal);
            let api = (*base_client).clone().with_session(
                session.token.clone(),
                session.scope.clone(),
                expire_session.clone(),
            );
            let key = session.workbench_key();

            let on_scope_change = {
                let gate = gate.clone();
                let notice = notice.clone();
                let session = session.clone();
                Callback::from(move |scope: Scope| {
                    if scope == session.scope {
                        return;
                    }
                    let mut next = session.clone();
                    next.scope = scope;
                    notice.set(None);
                    gate.set(AuthGate::SignedIn(next));
                })
            };
            let on_logout = {
                let gate = gate.clone();
                let notice = notice.clone();
                let base_client = (*base_client).clone();
                let token = session.token.clone();
                Callback::from(move |_| {
                    let client = base_client.clone().with_token(token.clone());
                    clear_session_token();
                    notice.set(None);
                    gate.set(AuthGate::SignedOut);
                    spawn_local(async move {
                        let _ = client.logout().await;
                    });
                })
            };

            html! {
                <ContextProvider<ApiClient> context={api}>
                    <Workbench
                        key={key}
                        principal={session.principal.clone()}
                        scopes={scopes}
                        scope={session.scope.clone()}
                        can_write={session.principal.can_write(&session.scope)}
                        on_scope_change={on_scope_change}
                        on_logout={on_logout}
                    />
                </ContextProvider<ApiClient>>
            }
        }
    }
}

#[derive(Properties, PartialEq)]
struct WorkbenchProps {
    principal: Principal,
    scopes: Vec<Scope>,
    scope: Scope,
    can_write: bool,
    on_scope_change: Callback<Scope>,
    on_logout: Callback<()>,
}

#[function_component(Workbench)]
fn workbench(props: &WorkbenchProps) -> Html {
    let api = use_context::<ApiClient>().unwrap_or_default();
    let overview = use_state(|| None::<OverviewResponse>);
    let overview_error = use_state(|| None::<String>);
    let active_collection = use_state(|| None::<String>);
    let refresh_nonce = use_state(|| 0u32);
    let category = use_state(|| Category::Overview);
    let alive = use_mut_ref(|| true);
    let overview_request = use_mut_ref(|| 0u64);

    {
        let alive = alive.clone();
        use_effect_with((), move |_| {
            *alive.borrow_mut() = true;
            move || *alive.borrow_mut() = false
        });
    }

    let load_overview = {
        let api = api.clone();
        let overview = overview.clone();
        let overview_error = overview_error.clone();
        let active_collection = active_collection.clone();
        let alive = alive.clone();
        let overview_request = overview_request.clone();
        Callback::from(move |_| {
            let api = api.clone();
            let overview = overview.clone();
            let overview_error = overview_error.clone();
            let active_collection = active_collection.clone();
            let alive = alive.clone();
            let overview_request = overview_request.clone();
            let request_id = {
                let mut sequence = overview_request.borrow_mut();
                *sequence = sequence.wrapping_add(1);
                *sequence
            };
            spawn_local(async move {
                let response = api.overview().await;
                if !*alive.borrow() || *overview_request.borrow() != request_id {
                    return;
                }
                match response {
                    Ok(data) => {
                        let current = (*active_collection).clone();
                        let next = match current.clone() {
                            Some(name)
                                if data
                                    .collections
                                    .iter()
                                    .any(|collection| collection.name == name) =>
                            {
                                Some(name)
                            }
                            _ => data
                                .collections
                                .first()
                                .map(|collection| collection.name.clone()),
                        };
                        if next != current {
                            active_collection.set(next);
                        }
                        overview.set(Some(data));
                        overview_error.set(None);
                    }
                    Err(failure) => overview_error.set(Some(failure.message)),
                }
            });
        })
    };

    {
        let load = load_overview.clone();
        // Restart the polling loop if the injected API endpoint changes.
        let api = api.clone();
        use_effect_with(api, move |_| {
            load.emit(());
            let tick = load.clone();
            let interval = Interval::new(4_000, move || tick.emit(()));
            move || drop(interval)
        });
    }

    let refresh_all = {
        let load = load_overview.clone();
        let nonce = refresh_nonce.clone();
        Callback::from(move |_| {
            load.emit(());
            nonce.set(*nonce + 1);
        })
    };
    let on_collection = {
        let active_collection = active_collection.clone();
        Callback::from(move |name: String| active_collection.set(Some(name)))
    };
    let on_overview_refresh = {
        let load = load_overview.clone();
        Callback::from(move |_| load.emit(()))
    };

    let set_category = {
        let category = category.clone();
        Callback::from(move |next: Category| category.set(next))
    };
    let open_ingest = {
        let set = set_category.clone();
        let can_write = props.can_write;
        Callback::from(move |_| {
            if can_write {
                set.emit(Category::Ingest);
            }
        })
    };
    let open_search = {
        let set = set_category.clone();
        Callback::from(move |_| set.emit(Category::Search))
    };

    let active_category = if *category == Category::Ingest && !props.can_write {
        Category::Overview
    } else {
        *category
    };
    let nav = html! {
        <CategoryNav
            active={active_category}
            can_ingest={props.can_write}
            on_select={set_category.clone()}
        />
    };

    let collections = overview
        .as_ref()
        .map(|data| data.collections.clone())
        .unwrap_or_default();
    let qdrant_ready = overview
        .as_ref()
        .map(|data| data.qdrant.ready)
        .unwrap_or(false);
    let embedding_configured = overview
        .as_ref()
        .map(|data| data.embedding.configured)
        .unwrap_or(false);

    html! {
        <div class="wb-shell">
            <Nav
                qdrant_ready={qdrant_ready}
                loaded={overview.is_some()}
                principal={props.principal.clone()}
                scopes={props.scopes.clone()}
                scope={props.scope.clone()}
                on_scope_change={props.on_scope_change.clone()}
                on_logout={props.on_logout.clone()}
            />
            <div class="wb-body">
                <div class={classes!("wb-view", (active_category == Category::Overview).then_some("is-active"))}>
                    <OverviewSection
                        nav={nav.clone()}
                        overview={(*overview).clone()}
                        error={(*overview_error).clone()}
                        on_refresh={on_overview_refresh}
                        on_open_search={open_search.clone()}
                    />
                </div>
                { if props.can_write {
                    html! {
                        <div class={classes!("wb-view", (active_category == Category::Ingest).then_some("is-active"))}>
                            <PipelineSection
                                nav={nav.clone()}
                                collections={collections.clone()}
                                active_collection={(*active_collection).clone()}
                                embedding_configured={embedding_configured}
                                on_collection={on_collection.clone()}
                                on_done={refresh_all.clone()}
                                on_view_browser={open_search.clone()}
                            />
                        </div>
                    }
                } else { Html::default() } }
                <div class={classes!("wb-view", (active_category == Category::Search).then_some("is-active"))}>
                    <BrowserSection
                        nav={nav.clone()}
                        collections={collections}
                        active_collection={(*active_collection).clone()}
                        on_collection={on_collection}
                        refresh_nonce={*refresh_nonce}
                        embedding_configured={embedding_configured}
                        can_write={props.can_write}
                        on_changed={refresh_all.clone()}
                        on_open_ingest={open_ingest}
                    />
                </div>
            </div>
        </div>
    }
}

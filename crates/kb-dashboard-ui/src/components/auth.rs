//! Login screen for the scoped workbench.

use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlInputElement;
use yew::prelude::*;

use crate::api::{ApiClient, ApiError};
use crate::auth::LoginResponse;
use crate::components::ui::Spinner;
use crate::icons;

#[derive(Properties, PartialEq)]
pub struct LoginScreenProps {
    pub client: ApiClient,
    #[prop_or_default]
    pub notice: Option<String>,
    pub on_signed_in: Callback<LoginResponse>,
}

#[function_component(LoginScreen)]
pub fn login_screen(props: &LoginScreenProps) -> Html {
    let username = use_node_ref();
    let password = use_node_ref();
    let submitting = use_state(|| false);
    let error = use_state(|| None::<String>);

    let on_submit = {
        let client = props.client.clone();
        let on_signed_in = props.on_signed_in.clone();
        let username = username.clone();
        let password = password.clone();
        let submitting = submitting.clone();
        let error = error.clone();
        Callback::from(move |event: SubmitEvent| {
            event.prevent_default();
            if *submitting {
                return;
            }
            let (Some(username_input), Some(password_input)) = (
                username.cast::<HtmlInputElement>(),
                password.cast::<HtmlInputElement>(),
            ) else {
                return;
            };
            let username_value = username_input.value().trim().to_owned();
            let password_value = password_input.value();
            if username_value.is_empty() || password_value.is_empty() {
                error.set(Some("请输入用户名和密码。".to_string()));
                return;
            }
            submitting.set(true);
            error.set(None);
            let client = client.clone();
            let on_signed_in = on_signed_in.clone();
            let submitting = submitting.clone();
            let error = error.clone();
            spawn_local(async move {
                match client.login(&username_value, &password_value).await {
                    Ok(response) => {
                        if response.token.trim().is_empty() {
                            error.set(Some("登录响应缺少会话凭据。".to_string()));
                        } else if !response.user.is_usable() {
                            let api = client.clone().with_token(response.token.clone());
                            let _ = api.logout().await;
                            error.set(Some("该账号已停用或资料无效。".to_string()));
                        } else {
                            on_signed_in.emit(response);
                            return;
                        }
                    }
                    Err(failure) => error.set(Some(login_failure_message(&failure))),
                }
                submitting.set(false);
            });
        })
    };

    let displayed_error = (*error).clone().or_else(|| props.notice.clone());

    html! {
        <div class="auth-page">
            <div class="auth-shell">
                <section class="auth-intro" aria-label="Qdrant_Rust 知识工作台">
                    <div class="auth-brand">
                        { icons::logo() }
                        <span class="brand-text">
                            <span class="brand-name">{ "Qdrant_Rust" }</span>
                        </span>
                    </div>
                    <div class="auth-intro-copy">
                        <h1>{ "知识工作台" }</h1>
                        <p>{ "浏览和检索个人、所属部门及公司的知识库。" }</p>
                    </div>
                </section>

                <section class="auth-card">
                    <div class="auth-card-head">
                        <h2>{ "账号登录" }</h2>
                    </div>

                    <form class="auth-form" method="post" onsubmit={on_submit}>
                        <label class="field">
                            <span class="field-label">{ "用户名" }</span>
                            <input
                                class="input auth-input"
                                type="text"
                                name="username"
                                autocomplete="username"
                                ref={username}
                                required=true
                                disabled={*submitting}
                                autofocus=true
                            />
                        </label>
                        <label class="field">
                            <span class="field-label">{ "密码" }</span>
                            <input
                                class="input auth-input"
                                type="password"
                                name="password"
                                autocomplete="current-password"
                                ref={password}
                                required=true
                                disabled={*submitting}
                            />
                        </label>

                        { if let Some(message) = displayed_error {
                            html! {
                                <p class="auth-notice is-error" role="alert">
                                    <span class="status-dot"></span>
                                    { message }
                                </p>
                            }
                        } else { Html::default() } }

                        <button class="button button-primary auth-submit" type="submit" disabled={*submitting}>
                            { if *submitting { html! { <Spinner /> } } else { icons::chevron_right() } }
                            { if *submitting { "正在验证…" } else { "登录" } }
                        </button>
                    </form>
                </section>
            </div>
        </div>
    }
}

fn login_failure_message(failure: &ApiError) -> String {
    if failure.is_unauthorized() {
        "用户名或密码错误。".to_string()
    } else if failure.status == Some(403) {
        "当前账号无权进入工作台。".to_string()
    } else {
        failure.message.clone()
    }
}

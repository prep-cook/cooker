//! `/admin/v0` (EXPERIMENTAL). Each operation is declared once, on its handler, and
//! listed once in [`operations`]; [`router`] and [`document`] are both built from that
//! list, so a route is not served without being described.

use std::borrow::Cow;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::MethodRouter;
use serde::Serialize;
#[cfg(test)]
use utoipa::openapi::security::{ApiKey, ApiKeyValue, Http, HttpAuthScheme, SecurityRequirement, SecurityScheme};
#[cfg(test)]
use utoipa::openapi::{
    ComponentsBuilder, HeaderBuilder, InfoBuilder, ObjectBuilder, OpenApi, OpenApiBuilder, Ref, RefOr, Schema, Type,
    path::{ParameterBuilder, ParameterIn},
    schema::AdditionalProperties,
};
use utoipa::{ToResponse, ToSchema};

use self::registry::{Registry, routes};
use super::{Management, access, admin, methods, observability};
use crate::observability::api::is_v0_path;
use crate::routes::{REDIRECT, public};

pub(super) mod credentials;
mod logs;
mod model_prices;
mod passkeys;
mod quota;
mod quota_probes;
mod registry;
mod session;
mod usage;
mod usage_costs;

/// N of `Ck-API-Version: 0.N`, which is also the document's `info.version`. Every change to
/// `api/openapi.json` raises it; tools/changelog.py checks that.
pub const API_VERSION: &str = "0.20";
/// The header that names [`API_VERSION`], in answers and in requests.
pub const API_VERSION_HEADER: &str = "ck-api-version";

/// The names of the credentials in the document.
#[cfg(test)]
const MANAGEMENT_KEY: &str = "managementKey";
#[cfg(test)]
const SESSION_COOKIE: &str = "dashboardSession";
#[cfg(test)]
const SESSION_HEADER: &str = "dashboardHeader";

/// The versions of the management API that this server speaks.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct AdminVersions {
    /// One entry per version.
    versions: Vec<AdminVersion>,
    /// Whether the dashboard can use passkeys at the address of this request: it is the one that
    /// `management.passkey-origin` names. Says nothing about whether a passkey exists.
    passkeys: bool,
}

/// One version of the management API.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct AdminVersion {
    /// Name of the version, as in its paths: `v0`.
    id: &'static str,
    /// `EXPERIMENTAL`: the API changes without backward compatibility.
    status: &'static str,
    /// `0.N`. A client sends it as `Ck-API-Version`.
    version: &'static str,
    /// Where the version is.
    links: Vec<Link>,
}

/// A link to a resource.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Link {
    /// What the target is to this resource: `self`, `next` or `previous`.
    pub(crate) rel: &'static str,
    /// Relative to the URL of the answer, so that a path prefix in front of the server stays.
    pub(crate) href: Cow<'static, str>,
}

/// API version
///
/// Each version that this server speaks, with its `0.N`, and whether a sign-in page at this
/// address can offer passkeys. Needs no key. Answers 404 while management is disabled.
#[utoipa::path(
    get,
    path = "/admin",
    operation_id = "getApiVersion",
    tag = "server",
    responses(
        (status = 200, description = "The versions.", body = AdminVersions,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 404, response = Errors),
    ),
    security(()),
)]
async fn api_version(State(state): State<Arc<Management>>, req: Request) -> Response {
    if !state.access.available() {
        return admin::unknown_route();
    }
    let v0 = AdminVersion {
        id: "v0",
        status: "EXPERIMENTAL",
        version: API_VERSION,
        links: vec![Link {
            rel: "self",
            href: "admin/v0".into(),
        }],
    };
    let (parts, _) = req.into_parts();
    let from = session::caller(&state, &parts);
    let answer = AdminVersions {
        versions: vec![v0],
        passkeys: super::passkeys::offered(&state.rt.config(), &parts, from.trusted_proxy),
    };
    ([(header::CACHE_CONTROL, "no-store")], Json(answer)).into_response()
}

/// The 406 for a `/admin/v0` request that names another version, or sends several. It comes
/// before the key is looked at, so before anything is changed, and on unknown routes as on
/// served ones; it tells no more than `GET /admin` tells anyone, and like it says nothing
/// while management is disabled.
pub(super) fn other_version(state: &Management, request: &Request) -> Option<Response> {
    if !is_v0_path(request.uri().path()) || !state.access.available() {
        return None;
    }
    let mut named = request.headers().get_all(API_VERSION_HEADER).iter();
    match (named.next(), named.next()) {
        (None, _) => None,
        (Some(only), None) if only == API_VERSION => None,
        _ => Some(admin::version_mismatch()),
    }
}

/// A refused credential under `/admin`, 401 or 403.
pub(super) fn denied(state: &Management, status: StatusCode, message: &str) -> Response {
    let code = if status == StatusCode::UNAUTHORIZED {
        "unauthorized"
    } else {
        "forbidden"
    };
    admin::error(state, status.as_u16(), code, message)
}

/// The body of every error answer.
#[derive(Serialize, ToResponse)]
#[response(
    description = "The request was refused or failed.",
    headers(("X-Request-Id" = String, description = "Id of this request, also in the body and the access log."))
)]
pub(crate) struct Errors {
    /// What was wrong: one entry.
    pub(crate) errors: Vec<ErrorObject>,
}

/// One refusal or failure.
#[derive(Serialize, ToSchema)]
pub(crate) struct ErrorObject {
    /// Id of the request, also sent as `X-Request-Id`.
    pub(crate) request_id: String,
    /// Stable name of the error. Classify by this, not by the texts.
    pub(crate) code: &'static str,
    /// HTTP status of the answer.
    pub(crate) status: u16,
    /// What `code` means.
    pub(crate) title: &'static str,
    /// What happened to this request.
    pub(crate) detail: String,
    /// Related links. Empty for now.
    pub(crate) links: Vec<String>,
    /// The verification page, when the provider supplied an allowed link.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) verify: Option<String>,
    /// The resource the error is about, where there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) resource: Option<String>,
    /// JSON pointer to the refused value, where there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) pointer: Option<String>,
    /// JSON pointers, where several values were refused.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) pointers: Vec<String>,
}

/// Every operation: the handlers of `/admin/v0` passed through `guard`, the one that needs
/// no key through `open`, and the callback that a browser without a key reaches through
/// `redirect`. The dashboard's session checks a credential itself: it passes through
/// `own_check`, its sign-out through `sign_out`, and its sign-in with a passkey, whose
/// credential is the passkey, through `keyless`.
fn operations(
    registry: Registry,
    guard: impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
    open: impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
    own_check: impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
    sign_out: impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
    redirect: impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
    keyless: impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
) -> Registry {
    let registry = registry
        .routes(routes!(api_version).map(&open))
        .routes(routes!(observability::latest_version).map(&guard))
        .routes(routes!(session::check, session::create).map(&own_check))
        .routes(routes!(session::revoke).map(&sign_out));
    let registry = passkeys::operations(registry, &guard, &own_check, &keyless)
        .routes(routes!(logs::read_logs, logs::clear_logs).map(&guard))
        .routes(routes!(logs::list_error_logs).map(&guard))
        .routes(routes!(logs::download_error_log).map(&guard))
        .routes(routes!(logs::download_request_log).map(&guard))
        .routes(routes!(usage::client_key_usage).map(&guard))
        .routes(routes!(usage::upstream_key_usage).map(&guard))
        .routes(routes!(usage::reset_upstream_key_cooldown).map(&guard))
        .routes(routes!(usage::drain_usage_queue).map(&guard))
        .routes(routes!(usage_costs::usage_costs).map(&guard))
        .routes(routes!(model_prices::list_model_prices).map(&guard))
        .routes(routes!(quota::fetch_credential_quota).map(&guard))
        .routes(routes!(quota_probes::create_probe).map(&guard));
    let registry = config::operations(registry, &guard)
        // Credentials.
        .routes(routes!(credentials::list, credentials::upload).map(&guard))
        .routes(routes!(credentials::batch::batch).map(&guard))
        .routes(routes!(credentials::get, credentials::patch, credentials::delete).map(&guard))
        .routes(routes!(credentials::test::test_credential).map(&guard))
        .routes(routes!(credentials::models).map(&guard))
        .routes(routes!(credentials::download).map(&guard))
        .routes(routes!(credentials::refresh).map(&guard))
        .routes(routes!(credentials::reset_cooldown).map(&guard))
        .routes(routes!(credentials::definitions).map(&guard));
    sign_ins::operations(registry, &guard, &redirect)
}

/// The served routes: each `/admin/v0` handler behind the management guard, `GET /admin` and
/// the sign-in callback open, the session behind availability alone, every other method of
/// their paths answered as an unknown route.
pub(super) fn router(state: &Arc<Management>) -> Router<Arc<Management>> {
    let guard = |handler: MethodRouter<Arc<Management>>| {
        methods().merge(handler.route_layer(from_fn_with_state(state.clone(), access::guard)))
    };
    let open = |handler: MethodRouter<Arc<Management>>| {
        methods().merge(handler.route_layer(public("the version a client needs before it has a key")))
    };
    let available = || from_fn_with_state(state.clone(), access::available);
    let own_check = |handler: MethodRouter<Arc<Management>>| methods().merge(handler.route_layer(available()));
    // Added to the path of `own_check`, which answers the other methods.
    let sign_out = |handler: MethodRouter<Arc<Management>>| {
        handler
            .route_layer(available())
            .route_layer(public("ends only the session of the sent cookie"))
    };
    let redirect = |handler: MethodRouter<Arc<Management>>| {
        let handler = handler.route_layer(available());
        methods().merge(handler.route_layer(public(REDIRECT)))
    };
    let keyless = |handler: MethodRouter<Arc<Management>>| {
        let handler = handler.route_layer(available());
        methods().merge(handler.route_layer(public("the passkey is the credential, checked by the operation")))
    };
    operations(Registry::default(), guard, open, own_check, sign_out, redirect, keyless).router
}

/// The version header, added here so that no handler repeats it: on each answer, and under
/// `/admin/v0` also on the request, with the 406 that refuses another version.
#[cfg(test)]
fn describe_version(api: &mut OpenApi) {
    let version = ObjectBuilder::new()
        .schema_type(Type::String)
        .enum_values(Some([API_VERSION]))
        .description(Some("The version of `/admin/v0`: `0.N`."));
    let sent = ParameterBuilder::new()
        .name("Ck-API-Version")
        .parameter_in(ParameterIn::Header)
        .schema(Some(Ref::from_schema_name("ApiVersion")))
        .description(Some(
            "The version the client speaks. Another value, or several, is refused with 406 and \
             `api.version_mismatch`; a request without the header claims none.",
        ));
    let answered = HeaderBuilder::new()
        .schema(Some(Ref::from_schema_name("ApiVersion")))
        .description(Some("The version this server speaks."));
    let components = api.components.get_or_insert_default();
    components.schemas.insert("ApiVersion".into(), version.into());
    components.parameters.insert("ApiVersion".into(), sent.build().into());
    components.headers.insert("ApiVersion".into(), answered.build().into());

    let header = || {
        let shared = Ref::new("#/components/headers/ApiVersion");
        ("Ck-API-Version".to_owned(), RefOr::Ref(shared))
    };
    if let Some(RefOr::T(errors)) = components.responses.get_mut("Errors") {
        errors.headers.extend([header()]);
    }
    for (path, item) in &mut api.paths.paths {
        let methods = [
            &mut item.get,
            &mut item.put,
            &mut item.post,
            &mut item.delete,
            &mut item.patch,
        ];
        for operation in methods.into_iter().flatten() {
            if is_v0_path(path) {
                let sent = RefOr::Ref(Ref::new("#/components/parameters/ApiVersion"));
                operation.parameters.get_or_insert_default().push(sent);
                let refused = RefOr::Ref(Ref::new("#/components/responses/Errors"));
                operation.responses.responses.insert("406".into(), refused);
            }
            for response in operation.responses.responses.values_mut() {
                if let RefOr::T(response) = response {
                    response.headers.extend([header()]);
                }
            }
        }
    }
}

/// What utoipa leaves out of a tagged enum: the description of the tag, the `op` of each
/// operation, and that an operation takes no field of another.
#[cfg(test)]
fn complete_operations(api: &mut OpenApi) {
    let schemas = &mut api.components.get_or_insert_default().schemas;
    let Some(RefOr::T(Schema::OneOf(operations))) = schemas.get_mut("ConfigOperation") else {
        return;
    };
    for variant in &mut operations.items {
        let RefOr::T(Schema::Object(variant)) = variant else {
            continue;
        };
        variant.additional_properties = Some(Box::new(AdditionalProperties::FreeForm(false)));
        if let Some(RefOr::T(Schema::Object(op))) = variant.properties.get_mut("op") {
            op.description = Some("What to do.".into());
        }
    }
}

// Describe the whole property so the description also covers the null case.
#[cfg(test)]
fn describe_nullable_fields(api: &mut OpenApi, schema: &str) {
    let schemas = &mut api.components.get_or_insert_default().schemas;
    let Some(RefOr::T(Schema::Object(row))) = schemas.get_mut(schema) else {
        return;
    };
    for field in row.properties.values_mut() {
        if let RefOr::T(Schema::OneOf(variants)) = field
            && let Some(RefOr::Ref(reference)) = variants.items.first_mut()
            && !reference.description.is_empty()
        {
            variants.description = Some(std::mem::take(&mut reference.description));
        }
    }
}

/// The statuses that the layers in front of every handler answer, added to each operation:
/// the body limit (413), shutdown (503) and under `/admin/v0` the guard (401, 403). One that
/// asks for the dashboard's header alone, or declares that it needs no key, has no credential
/// to refuse, so no 401.
#[cfg(test)]
fn add_shared_errors(api: &mut OpenApi) {
    let header_alone = [SecurityRequirement::new(SESSION_HEADER, Vec::<String>::new())];
    let keyless = [SecurityRequirement::default()];
    for (path, item) in &mut api.paths.paths {
        let shared: &[&str] = if is_v0_path(path) {
            &["401", "403", "413", "503"]
        } else {
            &["413", "503"]
        };
        let operations = [
            &mut item.get,
            &mut item.put,
            &mut item.post,
            &mut item.delete,
            &mut item.options,
            &mut item.head,
            &mut item.patch,
            &mut item.trace,
        ];
        for operation in operations.into_iter().flatten() {
            let security = operation.security.as_deref();
            let no_credential = security == Some(&header_alone[..]) || security == Some(&keyless[..]);
            for status in shared.iter().filter(|status| !(no_credential && **status == "401")) {
                let errors = || RefOr::Ref(Ref::from_response_name("Errors"));
                operation
                    .responses
                    .responses
                    .entry((*status).to_owned())
                    .or_insert_with(errors);
            }
        }
    }
}

#[cfg(test)]
fn document_base() -> OpenApi {
    let info = InfoBuilder::new()
        .title("Cooker management API")
        .version(API_VERSION)
        .description(Some("The `/admin/v0` operations. EXPERIMENTAL."));
    let mut key = Http::new(HttpAuthScheme::Bearer);
    key.description = Some("The management key, as `Authorization: Bearer <key>`.".into());
    let cookie = ApiKeyValue::with_description(
        super::session::COOKIE,
        "Cookie of a dashboard session, set by a sign-in. Read only when no bearer key is sent, and only \
         on a same-origin request that also carries the secret of that session in `X-Ck-Dashboard`.",
    );
    let header = ApiKeyValue::with_description(
        super::session::DASHBOARD,
        "The `dashboard_token` that the sign-in answered, beside the cookie of that session. An operation \
         that asks for this header alone takes any value.",
    );
    let shared = ComponentsBuilder::new()
        .schema_from::<ErrorObject>()
        .schema_from::<session::SignIn>()
        .schema_from::<credentials::test::CredentialTest>()
        .response_from::<Errors>()
        .security_scheme(MANAGEMENT_KEY, SecurityScheme::Http(key))
        .security_scheme(SESSION_COOKIE, SecurityScheme::ApiKey(ApiKey::Cookie(cookie)))
        .security_scheme(SESSION_HEADER, SecurityScheme::ApiKey(ApiKey::Header(header)));
    // Either of the two, on every operation that does not declare its own.
    let none = Vec::<String>::new;
    let security = [
        SecurityRequirement::new(MANAGEMENT_KEY, none()),
        SecurityRequirement::new(SESSION_COOKIE, none()).add(SESSION_HEADER, none()),
    ];
    OpenApiBuilder::new()
        .info(info)
        .components(Some(shared.build()))
        .security(Some(security))
        .build()
}

/// `api/openapi.json`: the same bytes on every run, as the maps of the document are sorted.
#[cfg(test)]
pub(crate) fn document() -> String {
    let bare = |it| it;
    let registry = operations(Registry::describe(document_base()), bare, bare, bare, bare, bare, bare);
    let mut api = registry.api.unwrap().into_openapi();
    add_shared_errors(&mut api);
    complete_operations(&mut api);
    describe_nullable_fields(&mut api, "ModelPriceRow");
    describe_nullable_fields(&mut api, "KeyCounts");
    describe_nullable_fields(&mut api, "CredentialTestResult");
    describe_version(&mut api);
    serde_json::to_string_pretty(&api).expect("a document of strings and maps") + "\n"
}

mod config;
mod config_documents;
mod config_page;
mod config_resources;
mod config_revisions;
mod credential_imports;
pub(super) mod credential_sources;
pub(super) mod sign_in_callback;
pub(super) mod sign_ins;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod version_tests;

use std::sync::Arc;

use axum::Router;
use axum::routing::MethodRouter;
#[cfg(test)]
use utoipa::openapi::OpenApi;
#[cfg(test)]
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouter};

use super::Management;

pub(super) type Methods = MethodRouter<Arc<Management>>;

pub(super) struct Route {
    pub(super) path: String,
    pub(super) methods: Methods,
    #[cfg(test)]
    pub(super) describe: fn() -> UtoipaMethodRouter<Arc<Management>>,
}

impl Route {
    pub(super) fn map(mut self, guard: impl FnOnce(Methods) -> Methods) -> Self {
        self.methods = guard(self.methods);
        self
    }
}

#[derive(Default)]
pub(super) struct Registry {
    pub(super) router: Router<Arc<Management>>,
    #[cfg(test)]
    pub(super) api: Option<OpenApiRouter<Arc<Management>>>,
}

impl Registry {
    pub(super) fn routes(mut self, route: Route) -> Self {
        self.router = self.router.route(&route.path, route.methods);
        #[cfg(test)]
        if let Some(api) = self.api.take() {
            self.api = Some(api.routes((route.describe)()));
        }
        self
    }

    #[cfg(test)]
    pub(super) fn describe(base: OpenApi) -> Self {
        Self {
            api: Some(OpenApiRouter::with_openapi(base)),
            ..Self::default()
        }
    }
}

// Read only the path and methods at startup; the other metadata is for the contract.
macro_rules! routes {
    ($($first:ident)::+ $(, $($rest:ident)::+)* $(,)?) => {{
        let path = <routes!(@meta ; $($first)::+) as utoipa::Path>::path();
        let methods = routes!(@add $crate::management::api::v0::registry::Methods::new(); $($first)::+);
        $(
            #[cfg(test)]
            assert_eq!(path, <routes!(@meta ; $($rest)::+) as utoipa::Path>::path());
            let methods = routes!(@add methods; $($rest)::+);
        )*
        $crate::management::api::v0::registry::Route {
            path,
            methods,
            #[cfg(test)]
            describe: || utoipa_axum::routes!($($first)::+ $(, $($rest)::+)*),
        }
    }};
    (@add $methods:expr; $($handler:ident)::+) => {{
        use utoipa_axum::PathItemExt as _;
        <routes!(@meta ; $($handler)::+) as utoipa::Path>::methods()
            .iter()
            .fold($methods, |router, method| router.on(method.to_method_filter(), $($handler)::+))
    }};
    (@meta $($prefix:ident ::)* ; $handler:ident) => {
        utoipa_axum::paste! { $($prefix ::)* [<__path_ $handler>] }
    };
    (@meta $($prefix:ident ::)* ; $module:ident :: $($rest:tt)+) => {
        routes!(@meta $($prefix ::)* $module :: ; $($rest)+)
    };
}

pub(super) use routes;

//! One private text request, without selection, affinity, failover or history.

use super::*;
use ck_data_control::select::Pick;
use ck_provider::credential::Credential;
use ck_provider::thinking;

/// A text test must work under both the public name and its first upstream name.
pub(crate) fn test_model(
    aliases: &HashMap<String, Vec<registry::OAuthAlias>>,
    credential: &Credential,
    model: &registry::Spec,
) -> Option<String> {
    let text = |list: &[String]| list.is_empty() || list.iter().any(|s| s.eq_ignore_ascii_case("text"));
    let chat = |name: &str| check_route_only(gojson::trim(canonical_model_raw(name)), None).is_ok();
    if !chat(&model.id) || !text(&model.supported_input_modalities) || !text(&model.supported_output_modalities) {
        return None;
    }
    let (wire, _) = registry::execution_models(aliases, credential, &model.id);
    wire.into_iter().next().filter(|name| chat(name))
}

pub(crate) fn choose<'a>(
    rt: &Runtime,
    config: &Config,
    credential: &Credential,
    models: &'a [registry::Spec],
    requested: Option<&str>,
) -> Option<&'a registry::Spec> {
    let aliases = registry::global_aliases(config);
    models
        .iter()
        .filter(|m| requested.is_none_or(|name| m.id == name))
        .filter_map(|m| {
            let wire = test_model(&aliases, credential, m)?;
            let price = rt.costs.unit_price(config, credential, &wire);
            Some((price, m))
        })
        // Unpriced models come last, in listing order.
        .min_by_key(|(price, _)| (price.is_none(), *price))
        .map(|(_, m)| m)
}

fn prompt(model: &registry::Spec) -> Bytes {
    let mut body = serde_json::json!({"model": model.id, "messages":[{"role":"user", "content":"Hi"}],
        "max_tokens":1, "store":false});
    if let Some(support) = &model.thinking {
        let effort = if support.zero_allowed || thinking::has_level(&support.levels, "none") {
            "none".to_owned()
        } else {
            thinking::snap_level("minimal", &support.levels)
        };
        body["reasoning_effort"] = effort.into();
    }
    body.to_string().into()
}

pub(crate) async fn execute(
    rt: &Arc<Runtime>,
    snapshot: RoutingSnapshot,
    c: &Arc<Credential>,
    model: &registry::Spec,
) -> Result<u16, (ExecError, Arc<Credential>)> {
    let failure = |error| (error, c.clone());
    let config = snapshot.view.config().clone();
    let registry = rt.registry_for(&config, snapshot.epoch, &snapshot.credentials);
    let aliases = registry::global_aliases(&config);
    let mut chat = private_chat::PrivateChat::new(rt, &model.id, prompt(model), None).map_err(failure)?;
    let mut run = chat.run(config, snapshot.rules, registry, &aliases, None);
    run.epoch = snapshot.epoch;
    let lease = run.test_lease(c.clone(), &model.id);
    let mut lease = run.prepare(lease).await.map_err(failure)?;
    let target = run.upstream_models(&lease.candidate, &lease.routed.route);
    let (upstream, row) = target.models.first().ok_or_else(|| failure(defective()))?;
    lease.execution_model = registry::state_model(
        &target.selection_model,
        &target.route_model,
        upstream,
        target.models.len() > 1,
    );
    let ask = Ask {
        upstream,
        row: *row,
        shown: target.shown.as_deref(),
        repair: false,
    };
    match run.attempt_model(lease, ask, &mut false, &mut false).await {
        Ran::Judged(_, status) => Ok(status),
        Ran::Failed(error, lease, _) => {
            let (outcome, _) = run.verdict(&lease, upstream, &error);
            let sent = lease.credential().clone();
            lease.complete(outcome);
            Err((error, sent))
        }
        Ran::Stop(error, lease) => {
            let sent = lease.credential().clone();
            run.release_stopped(lease, &error);
            Err((error, sent))
        }
        Ran::Skip(error, lease) => Err((error, lease.credential().clone())),
        Ran::Unavailable => Err(failure(ExecError::local(
            409,
            FailureScope::Credential,
            "credential no longer available",
        ))),
        Ran::Repair(_) | Ran::Committed(_) => Err(failure(defective())),
    }
}

impl Run<'_> {
    fn test_lease(&self, c: Arc<Credential>, model: &str) -> Lease {
        let routed = Arc::new(Routed {
            routing: self.routing.clone(),
            route: RouteMatch {
                model: model.to_owned(),
                providers: vec![registry::provider_key(&c)],
                ..Default::default()
            },
            session: SessionKeys::default(),
            lcp: None,
        });
        let selection = registry::selection_model(self.aliases, &c, model);
        let picked = Picked {
            index: 0,
            pick: Pick::Fresh,
            id: c.id.clone(),
            model: selection.clone(),
            revision: c.revision,
            generation: self.rt.control.selector().upstream().generation(),
            seq: 0,
            lcp: None,
        };
        let candidate = Arc::new(ProviderCandidate::new(
            c,
            &self.rules,
            model,
            selection,
            Windows::default(),
        ));
        let mut lease = Lease::new(
            self.rt.control.clone(),
            self.rt.store.clone(),
            routed,
            candidate,
            picked,
            false,
        );
        lease.account_test = true;
        lease
    }
}

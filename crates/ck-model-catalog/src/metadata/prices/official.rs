use ck_config::model_prices::{Decimal, Rates};

use super::query_segment;

// Standard prices from https://developers.openai.com/api/docs/pricing, read 2026-12-30.
// Use text input rates because the price list has only one input rate.
const OPENAI_IMAGE: Rates = [
    Some(Decimal::thousandths(5_000)),
    Some(Decimal::thousandths(30_000)),
    Some(Decimal::thousandths(1_250)),
    None,
];
const PRICES: &[(&str, Rates)] = &[
    ("openai/gpt-image-2.5-flare", OPENAI_IMAGE),
    ("openai/gpt-image-2.5-sunburst", OPENAI_IMAGE),
    ("openai/gpt-image-2.6-flare", OPENAI_IMAGE),
    ("openai/gpt-image-2.6-sunburst", OPENAI_IMAGE),
];

pub(super) fn rates(model: &str) -> Option<Rates> {
    // These maker IDs have unique model names, so match the last segment as the bundled list does.
    let name = query_segment(model);
    PRICES
        .iter()
        .find_map(|(id, rates)| (query_segment(id) == name).then_some(*rates))
}

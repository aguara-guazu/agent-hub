//! What the models cost, in dollars per million tokens, as their makers publish it: Anthropic in
//! <https://platform.claude.com/docs/en/about-claude/pricing> and OpenAI in
//! <https://developers.openai.com/api/docs/pricing>.

use hub_js::parse_date;

struct Rates {
    input: f64,
    output: f64,
    cache_read: f64,
    /// Kept for a short while: 5 minutes with Anthropic and 30 with OpenAI.
    cache_write: f64,
    /// Kept for longer: 1 hour with Anthropic and 12 with OpenAI. Codex does not say for how long,
    /// and its writes count as short.
    cache_write_long: f64,
}

struct Price {
    model: &'static str,
    /// The day the model came out or, without it, the day the price was read.
    since: &'static str,
    rates: Rates,
    /// The ones of a request with more context than this.
    above: Option<(f64, Rates)>,
    window: Option<f64>,
}

const fn rates(
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
    cache_write_long: f64,
) -> Rates {
    Rates {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_long,
    }
}

/// Only the models that were seen in a session.
const PRICES: [Price; 9] = [
    Price {
        model: "claude-opus-5-5",
        since: "2026-09-22",
        rates: rates(4.0, 20.0, 0.2, 5.0, 8.0),
        above: None,
        window: Some(1_000_000.0),
    },
    Price {
        model: "gpt-6-astra",
        since: "2026-09-03",
        rates: rates(10.0, 50.0, 1.0, 12.5, 25.0),
        above: Some((272_000.0, rates(20.0, 75.0, 2.0, 25.0, 50.0))),
        window: Some(1_050_000.0),
    },
    Price {
        model: "claude-haiku-5-5",
        since: "2026-11-06",
        rates: rates(0.1, 0.5, 0.01, 0.125, 0.2),
        above: Some((100_000.0, rates(0.5, 2.5, 0.05, 0.625, 1.0))),
        window: Some(1_000_000.0),
    },
    Price {
        model: "claude-sonnet-5-5",
        since: "2026-11-06",
        rates: rates(2.0, 10.0, 0.1, 2.5, 4.0),
        above: None,
        window: Some(1_000_000.0),
    },
    Price {
        model: "claude-fable-5-1",
        since: "2026-11-06",
        rates: rates(10.0, 50.0, 0.25, 12.5, 20.0),
        above: None,
        window: Some(1_000_000.0),
    },
    Price {
        model: "gpt-6.1-terra",
        since: "2026-11-06",
        rates: rates(1.0, 5.0, 0.05, 1.25, 2.5),
        above: Some((272_000.0, rates(2.0, 7.5, 0.1, 2.5, 5.0))),
        window: None,
    },
    Price {
        model: "gpt-6.1-sol",
        since: "2026-11-06",
        rates: rates(2.0, 10.0, 0.1, 2.5, 5.0),
        above: Some((272_000.0, rates(4.0, 15.0, 0.2, 5.0, 10.0))),
        window: None,
    },
    Price {
        model: "gpt-6-sol",
        since: "2026-11-06",
        rates: rates(2.0, 10.0, 0.2, 2.5, 5.0),
        above: Some((272_000.0, rates(4.0, 15.0, 0.4, 5.0, 10.0))),
        window: None,
    },
    Price {
        model: "gpt-5.6-terra",
        since: "2026-11-06",
        rates: rates(2.0, 12.0, 0.2, 2.5, 5.0),
        above: Some((272_000.0, rates(4.0, 18.0, 0.4, 5.0, 10.0))),
        window: None,
    },
];

/// The tokens of a request. `input` leaves out what came from the cache.
#[derive(Clone, Copy, Debug)]
pub struct Tokens {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    /// The part of `cache_write` that is kept for longer.
    pub cache_write_long: f64,
    pub context: Option<f64>,
}

/// The price that held at `at`. Before the first one that is known, that first one.
fn price(model: &str, at: Option<i64>) -> Option<&'static Price> {
    let own = || PRICES.iter().filter(|price| price.model == model);
    let since = |price: &&Price| parse_date(price.since);
    let held = own().filter(|price| at.is_none_or(|at| since(price).is_none_or(|from| from <= at)));
    held.max_by_key(since).or_else(|| own().min_by_key(since))
}

/// What a request cost, with the name of its price.
pub fn cost(model: &str, at: i64, used: &Tokens) -> Option<(f64, String)> {
    let price = price(model, Some(at))?;
    let rates = match &price.above {
        Some((limit, long)) if used.context.is_some_and(|context| context > *limit) => long,
        _ => &price.rates,
    };
    let short = (used.cache_write - used.cache_write_long).max(0.0);
    let writes = short * rates.cache_write + used.cache_write_long * rates.cache_write_long;
    let total = used.input * rates.input
        + used.output * rates.output
        + used.cache_read * rates.cache_read
        + writes;
    let name = format!("{}@{}", price.model, price.since);
    Some((total / 1_000_000.0, name))
}

/// How much context the model takes.
pub fn window(model: &str) -> Option<f64> {
    price(model, None)?.window
}

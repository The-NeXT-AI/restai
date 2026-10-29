//! Portal pricebook v2 parity: context tiers, TTL cache writes and media unit
//! rating must match the TypeScript engine in restai-portal bit for bit.
use restai_kernel::billing::BillingRecord;
use restai_kernel::{CacheWriteTier, ContextTier, MediaTier, Pricing};

fn token_price() -> Pricing {
    Pricing {
        currency: "USD".into(),
        input_per_million: Some("3".into()),
        output_per_million: Some("15".into()),
        cached_input_per_million: Some("0.3".into()),
        cache_creation_per_million: None,
        cache_writes: Some(vec![
            CacheWriteTier {
                ttl_seconds: 300,
                per_million: "3.75".into(),
            },
            CacheWriteTier {
                ttl_seconds: 3600,
                per_million: "6".into(),
            },
        ]),
        context_tiers: Some(vec![
            ContextTier {
                up_to_tokens: Some(200000),
                input_per_million: "1.25".into(),
                output_per_million: "10".into(),
                cached_input_per_million: None,
            },
            ContextTier {
                up_to_tokens: None,
                input_per_million: "2.5".into(),
                output_per_million: "15".into(),
                cached_input_per_million: None,
            },
        ]),
        media_tiers: None,
        max_units: None,
        minimum_units: None,
    }
}

fn rate(per_million: &str) -> u128 {
    let (whole, decimal) = per_million.split_once('.').unwrap_or((per_million, ""));
    let whole: u128 = whole.parse().unwrap();
    if decimal.is_empty() {
        return whole * 1_000_000_000;
    }
    let fraction: u128 = decimal.parse().unwrap();
    whole * 1_000_000_000 + fraction * 10u128.pow(9 - decimal.len() as u32)
}

fn unit_rate(per_unit: &str) -> u128 {
    let (whole, decimal) = per_unit.split_once('.').unwrap_or((per_unit, ""));
    let whole: u128 = whole.parse().unwrap();
    let mut fraction = decimal.to_string();
    while fraction.len() < 15 {
        fraction.push('0');
    }
    fraction.truncate(15);
    whole * 1_000_000_000_000_000 + fraction.parse::<u128>().unwrap()
}

#[test]
fn context_tiers_price_the_whole_request() {
    let compiled = token_price().compile().unwrap();
    let under = BillingRecord {
        input_tokens: Some(150000),
        output_tokens: Some(1000),
        ..Default::default()
    };
    assert_eq!(
        compiled.cost(&under).unwrap(),
        Some(150000 * rate("1.25") + 1000 * rate("10"))
    );
    // Crossing the tier doubles the ENTIRE request, not the excess.
    let over = BillingRecord {
        input_tokens: Some(200001),
        output_tokens: Some(1000),
        ..Default::default()
    };
    assert_eq!(
        compiled.cost(&over).unwrap(),
        Some(200001 * rate("2.5") + 1000 * rate("15"))
    );
}

#[test]
fn ttl_cache_writes_bill_per_declared_tier_and_fail_closed() {
    let compiled = token_price().compile().unwrap();
    let record = BillingRecord {
        input_tokens: Some(100000),
        output_tokens: Some(0),
        cached_input_tokens: Some(50000),
        cache_creation_input_tokens: Some(0),
        cache_write_ttls: Some(vec![
            restai_kernel::CacheWriteUse {
                ttl_seconds: 300,
                tokens: 30000,
            },
            restai_kernel::CacheWriteUse {
                ttl_seconds: 3600,
                tokens: 10000,
            },
        ]),
        ..Default::default()
    };
    // Input 100k sits in the base tier, whose cached rate falls back to the
    // plan-level cached price (0.3), exactly like the portal engine.
    assert_eq!(
        compiled.cost(&record).unwrap(),
        Some(10000 * rate("1.25") + 50000 * rate("0.3") + 30000 * rate("3.75") + 10000 * rate("6"))
    );
    // Undeclared TTLs are rejected instead of silently repriced.
    let undeclared = BillingRecord {
        input_tokens: Some(100000),
        output_tokens: Some(0),
        cache_write_ttls: Some(vec![restai_kernel::CacheWriteUse {
            ttl_seconds: 60,
            tokens: 1,
        }]),
        ..Default::default()
    };
    assert!(compiled.cost(&undeclared).is_err());
    // Legacy unattributed writes fall back to the tier's input price when the
    // pricebook carries no explicit creation rate (the >200k tier here).
    let legacy = BillingRecord {
        input_tokens: Some(200001),
        output_tokens: Some(0),
        cache_creation_input_tokens: Some(20000),
        ..Default::default()
    };
    assert_eq!(
        compiled.cost(&legacy).unwrap(),
        Some(180001 * rate("2.5") + 20000 * rate("2.5"))
    );
}

#[test]
fn media_plans_bill_units_per_tier_with_floor_and_bounds() {
    let pricing = Pricing {
        currency: "CNY".into(),
        input_per_million: None,
        output_per_million: None,
        cached_input_per_million: None,
        cache_creation_per_million: None,
        cache_writes: None,
        context_tiers: None,
        media_tiers: Some(vec![
            MediaTier {
                key: "720p".into(),
                per_unit: "0.9".into(),
            },
            MediaTier {
                key: "1080p".into(),
                per_unit: "1.2".into(),
            },
        ]),
        max_units: Some(600),
        minimum_units: Some(5),
    };
    let compiled = pricing.compile().unwrap();
    let record = BillingRecord {
        units: Some(10),
        tier: Some("1080p".into()),
        ..Default::default()
    };
    assert_eq!(compiled.cost(&record).unwrap(), Some(10 * unit_rate("1.2")));
    // The minimum billable floor applies before rating.
    let floor = BillingRecord {
        units: Some(3),
        tier: Some("720p".into()),
        ..Default::default()
    };
    assert_eq!(compiled.cost(&floor).unwrap(), Some(5 * unit_rate("0.9")));
    // Unknown tiers and over-cap units fail closed.
    let unknown = BillingRecord {
        units: Some(10),
        tier: Some("4k".into()),
        ..Default::default()
    };
    assert!(compiled.cost(&unknown).is_err());
    // Worst-case reservation covers the cap at the highest tier rate.
    assert_eq!(compiled.upper_bound(0, 0).unwrap(), 600 * unit_rate("1.2"));
}

#[test]
fn token_upper_bound_covers_every_tier_rate() {
    let compiled = token_price().compile().unwrap();
    // Worst input rate is the 1h cache write tier (6), worst output is 15.
    assert_eq!(
        compiled.upper_bound(1000, 10).unwrap(),
        1000 * rate("6") + 10 * rate("15")
    );
}

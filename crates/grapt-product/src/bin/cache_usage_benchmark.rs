use grapt_config::policy::{
    PrefixCoordinates, PrefixIdentityAuthority, PrefixIdentityError, PreparedPrefixPart, Secret,
};
use grapt_engine::cache_accounting::{
    CacheAttempt, CacheBoundsError, CacheMeasurementBounds, CacheMeasurementError, CacheProfile,
    CacheProfileError, CacheScorecard, CostTruth, PrefixTruth, RoutingKeyTruth,
};
use grapt_types::{
    reconcile_usage, AdapterVersion, AttemptUsage, ContextEpoch, ContributionId, PolicyVersion,
    PrefixBoundsError, PrefixIdentityBounds, PrefixKeyRealm, PrefixKeyVersion, PrefixLabelError,
    ProtocolVersion, ProviderCacheNamespace, TokenCount, TokenCountError, UsageField,
    UsageObservationPhase, UsageReconciliationError,
};
use serde::Serialize;

const BENCHMARK_ITERATIONS: u32 = 1_000_000;

#[derive(Debug, thiserror::Error)]
enum BenchmarkError {
    #[error("{0}")]
    TokenCount(#[from] TokenCountError),
    #[error("{0}")]
    Usage(#[from] UsageReconciliationError),
    #[error("{0}")]
    CacheBounds(#[from] CacheBoundsError),
    #[error("{0}")]
    CacheProfile(#[from] CacheProfileError),
    #[error("{0}")]
    PrefixLabel(#[from] PrefixLabelError),
    #[error("{0}")]
    PrefixBounds(#[from] PrefixBoundsError),
    #[error("{0}")]
    PrefixIdentity(#[from] PrefixIdentityError),
    #[error("{0}")]
    Measurement(#[from] CacheMeasurementError),
    #[error("benchmark adapter version is empty")]
    EmptyAdapterVersion,
    #[error("benchmark protocol version is empty")]
    EmptyProtocolVersion,
    #[error("benchmark policy version is empty")]
    EmptyPolicyVersion,
    #[error("benchmark contribution identity is empty")]
    EmptyContributionId,
    #[error("stable attempt count overflowed")]
    StableAttemptOverflow,
    #[error("cold attempt count overflowed")]
    ColdAttemptOverflow,
}

#[derive(Serialize)]
struct BenchmarkReceipt {
    schema: &'static str,
    candidate_binding: &'static str,
    iterations: u32,
    stable_attempts: u32,
    cold_attempts: u32,
    scorecard: CacheScorecard,
}

fn main() {
    let code = match run() {
        Ok(receipt) => match serde_json::to_string(&receipt) {
            Ok(encoded) => {
                println!("{encoded}");
                0
            }
            Err(error) => refuse(&format!("receipt encoding failed: {error}")),
        },
        Err(error) => refuse(&error.to_string()),
    };
    std::process::exit(code);
}

fn run() -> Result<BenchmarkReceipt, BenchmarkError> {
    let iterations = BENCHMARK_ITERATIONS;
    let stable_usage = usage(200, 800)?;
    // Both halves report the same positive provider cache read. Therefore the
    // exact 50/50 hit/miss split can only come from the keyed prefix
    // comparison; usage shape cannot make the cold half miss by itself.
    let cold_usage = usage(200, 800)?;
    let bounds = CacheMeasurementBounds::new(iterations, 1)?;
    let profile = CacheProfile::new("benchmark-responses")?;
    let authority = PrefixIdentityAuthority::new(
        PrefixKeyRealm::new("benchmark")?,
        PrefixKeyVersion::new("v1")?,
        Secret::new(b"benchmark-prefix-key".to_vec()),
    );
    let namespace = ProviderCacheNamespace::new("responses")?;
    let adapter =
        AdapterVersion::new("benchmark-adapter-v1").ok_or(BenchmarkError::EmptyAdapterVersion)?;
    let protocol = ProtocolVersion::new("benchmark-protocol-v1")
        .ok_or(BenchmarkError::EmptyProtocolVersion)?;
    let policy =
        PolicyVersion::new("benchmark-policy-v1").ok_or(BenchmarkError::EmptyPolicyVersion)?;
    let contribution =
        ContributionId::new("benchmark-system").ok_or(BenchmarkError::EmptyContributionId)?;
    let committed_parts = [PreparedPrefixPart {
        contribution: &contribution,
        bytes: b"stable-prefix",
    }];
    let cold_parts = [PreparedPrefixPart {
        contribution: &contribution,
        bytes: b"cold-prefix",
    }];
    let coordinates = PrefixCoordinates {
        namespace: &namespace,
        context_epoch: ContextEpoch::new(1),
        adapter: &adapter,
        protocol: &protocol,
        policy: &policy,
    };
    let receipt = authority.mint(
        coordinates,
        PrefixIdentityBounds::new(1, 32, 32)?,
        &committed_parts,
    )?;
    let mut scorecard = CacheScorecard::new();
    let mut stable_attempts = 0u32;
    let mut cold_attempts = 0u32;
    for ordinal in 0..iterations {
        let stable = ordinal % 2 == 0;
        let usage = if stable { &stable_usage } else { &cold_usage };
        let offered_parts = if stable {
            stable_attempts = stable_attempts
                .checked_add(1)
                .ok_or(BenchmarkError::StableAttemptOverflow)?;
            &committed_parts[..]
        } else {
            cold_attempts = cold_attempts
                .checked_add(1)
                .ok_or(BenchmarkError::ColdAttemptOverflow)?;
            &cold_parts[..]
        };
        let prefix = PrefixTruth::Verified(authority.compare_committed_prefix(
            &receipt,
            coordinates,
            offered_parts,
        )?);
        scorecard.observe(
            bounds,
            CacheAttempt {
                profile: profile.clone(),
                routing: RoutingKeyTruth::Present,
                prefix,
                usage,
                cost: CostTruth::Unavailable,
            },
        )?;
    }
    Ok(BenchmarkReceipt {
        schema: "grapt.cache.benchmark.v1",
        candidate_binding: "remote-compute-runner-receipt",
        iterations,
        stable_attempts,
        cold_attempts,
        scorecard,
    })
}

fn usage(fresh: u64, read: u64) -> Result<grapt_types::ReconciledUsage, BenchmarkError> {
    let fresh = TokenCount::new(fresh)?;
    let read = TokenCount::new(read)?;
    Ok(reconcile_usage(&[AttemptUsage::observed(
        UsageField::ABSENT,
        UsageField::reported(fresh),
        UsageField::ABSENT,
        UsageField::ABSENT,
        UsageField::reported(read),
        UsageField::reported(TokenCount::ZERO),
        UsageField::ABSENT,
        UsageObservationPhase::Terminal,
    )])?)
}

fn refuse(reason: &str) -> i32 {
    eprintln!("cache benchmark refused: {reason}");
    2
}

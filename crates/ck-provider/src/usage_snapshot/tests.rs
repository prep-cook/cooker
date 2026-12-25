use super::*;

#[test]
fn empty_root_uses_latest_choice_counts_and_retains_root_metadata() {
    let mut usage = Usage::default();
    let root = CanonicalUsage {
        service_tier: Some("priority".into()),
        dimensions: vec![("audio_tokens", Dimension::Count(5))],
        final_snapshot: true,
        ..CanonicalUsage::default()
    };
    usage.replace(None, root.clone());
    let named = CanonicalUsage {
        total_tokens: Some(50),
        ..CanonicalUsage::default()
    };
    usage.replace(Some("tool:separate".into()), named.clone());
    for (index, output) in [(0, 1), (0, 2), (1, 1)] {
        usage.choice(
            index,
            CanonicalUsage {
                input_tokens: Some(3),
                output_tokens: Some(output),
                total_tokens: Some(77),
                ..CanonicalUsage::default()
            },
        );
    }
    usage.fill_missing_root_counts();
    assert_eq!(
        usage.attempt(),
        Some(&CanonicalUsage {
            input_tokens: Some(3),
            output_tokens: Some(3),
            total_tokens: Some(6),
            ..root
        })
    );
    assert_eq!(usage.scoped().collect::<Vec<_>>(), [("tool:separate", &named)]);
}

#[test]
fn root_keeps_explicit_zero_in_each_count_position() {
    for (total, input, output) in [(Some(0), None, None), (None, Some(0), None), (None, None, Some(0))] {
        let mut usage = Usage::default();
        let root = CanonicalUsage {
            total_tokens: total,
            input_tokens: input,
            output_tokens: output,
            ..CanonicalUsage::default()
        };
        usage.replace(None, root.clone());
        usage.choice(
            0,
            CanonicalUsage {
                total_tokens: Some(4),
                ..CanonicalUsage::default()
            },
        );
        usage.fill_missing_root_counts();
        assert_eq!(usage.attempt(), Some(&root));
    }
}

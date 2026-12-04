use super::*;

#[test]
fn standard_spectral_indices_compile_and_evaluate() {
    // NDVI
    let ndvi = BandExpr::normalized_diff(0, 1).compile().unwrap();
    assert_eq!(ndvi.required_bands(), 2);
    assert!(ndvi.is_diffable());
    assert!((ndvi.eval_f64(&[0.6, 0.2]) - 0.5).abs() < 1e-12);
    assert!(ndvi.eval_f64(&[0.0, 0.0]).is_nan());

    // EVI (3 bands, diffable!)
    let evi = BandExpr::evi().compile_diffable().unwrap();
    assert_eq!(evi.required_bands(), 3);
    assert!(evi.is_diffable());
    let (nir, red, blue) = (0.5, 0.1, 0.05);
    let expected = 2.5 * (nir - red) / (nir + 6.0 * red - 7.5 * blue + 1.0);
    assert!((evi.eval_f64(&[nir, red, blue]) - expected).abs() < 1e-12);

    // SAVI (2 bands)
    let savi = BandExpr::savi().compile_diffable().unwrap();
    assert_eq!(savi.required_bands(), 2);
    let expected_savi = 1.5 * (nir - red) / (nir + red + 0.5);
    assert!((savi.eval_f64(&[nir, red]) - expected_savi).abs() < 1e-12);

    // MSAVI (2 bands)
    let msavi = BandExpr::msavi().compile_diffable().unwrap();
    assert_eq!(msavi.required_bands(), 2);
    let expected_msavi = (2.0 * nir + 1.0
        - ((2.0 * nir + 1.0).powi(2) - 8.0 * (nir - red))
            .max(0.0)
            .sqrt())
        * 0.5;
    assert!((msavi.eval_f64(&[nir, red]) - expected_msavi).abs() < 1e-12);

    // SAR ratio dB
    let sar = BandExpr::sar_ratio_db().compile_diffable().unwrap();
    assert!((sar.eval_f64(&[10.0, 1.0]) - 10.0).abs() < 1e-12);
    assert!(sar.eval_f64(&[-1.0, 1.0]).is_nan());

    // CHM = DSM - DEM
    let chm = BandExpr::chm();
    assert!(chm.preserves_band_units());
    assert!(!BandExpr::normalized_diff(0, 1).preserves_band_units());
    let chm_c = chm.compile_diffable().unwrap();
    assert!((chm_c.eval_f64(&[125.5, 100.0]) - 25.5).abs() < 1e-12);
}

#[test]
fn diff_sign_follows_post_minus_pre_and_pre_minus_post() {
    assert!((DiffSign::PostMinusPre.apply(0.2, 0.7) - 0.5).abs() < 1e-12);
    assert!((DiffSign::PreMinusPost.apply(0.7, 0.2) - 0.5).abs() < 1e-12);
    assert!(DiffSign::PreMinusPost.apply(f64::NAN, 0.2).is_nan());
    assert_eq!(DiffSign::PostMinusPre.as_u32(), 0);
    assert_eq!(DiffSign::PreMinusPost.as_u32(), 1);
}

#[test]
fn bounds_enforced_for_single_vs_diff_and_vm_limits() {
    // 4-band expression compiles single-epoch but rejects diffable.
    let four = BandExpr::parse("b0 + b1 + b2 + b3").unwrap();
    let compiled = four.compile().unwrap();
    assert_eq!(compiled.required_bands(), 4);
    assert!(!compiled.is_diffable());
    assert!((compiled.eval_f64(&[1.0, 2.0, 3.0, 4.0]) - 10.0).abs() < 1e-12);
    assert!(matches!(
        four.compile_diffable(),
        Err(BandExprError::NotDiffable {
            required_bands: 4,
            max_diff: 3
        })
    ));

    // b4 is out of range.
    assert!(matches!(
        BandExpr::parse("b4"),
        Err(BandExprError::BandIndexOutOfRange {
            index: 4,
            max_bands: 4
        })
    ));

    // Non-finite constant rejected.
    assert_eq!(
        BandExpr::Const(f64::NAN).compile(),
        Err(BandExprError::NonFiniteConstant)
    );
}

#[test]
fn parse_and_format_roundtrip_and_functions() {
    let expr =
        BandExpr::parse("clamp(2.5 * (b0 - b1) / (b0 + 6 * b1 - 7.5 * b2 + 1), -1, 1)").unwrap();
    let formatted = expr.format_expr();
    let reparsed = BandExpr::parse(&formatted).unwrap();
    let c1 = expr.compile().unwrap();
    let c2 = reparsed.compile().unwrap();
    for sample in [[0.5, 0.1, 0.05], [0.1, 0.8, 0.02], [0.9, 0.01, 0.01]] {
        assert!((c1.eval_f64(&sample) - c2.eval_f64(&sample)).abs() < 1e-12);
    }

    let nd = BandExpr::parse("nd(b0, b1)").unwrap().compile().unwrap();
    assert!((nd.eval_f64(&[0.7, 0.3]) - 0.4).abs() < 1e-12);

    let p = BandExpr::parse("pow(b0, 2) + abs(-b1)")
        .unwrap()
        .compile()
        .unwrap();
    assert!((p.eval_f64(&[3.0, 4.0]) - 13.0).abs() < 1e-12);
}

#[test]
fn normalized_diff_guards_negative_boa_reflectance_and_preserves_clean_display() {
    let builtin = BandExpr::normalized_diff(0, 1);
    assert_eq!(builtin.format_expr(), "(b0 - b1) / (b0 + b1)");

    let forms = [
        builtin.compile().unwrap(),
        BandExpr::parse("(b0 - b1) / (b0 + b1)")
            .unwrap()
            .compile()
            .unwrap(),
        BandExpr::parse("(b0 - b1) / (b1 + b0)")
            .unwrap()
            .compile()
            .unwrap(),
        BandExpr::parse("nd(b0, b1)").unwrap().compile().unwrap(),
    ];

    for compiled in forms {
        assert_eq!(
            compiled.ops(),
            &[
                op::encode(op::PUSH_BAND, 0),
                op::encode(op::PUSH_BAND, 1),
                op::encode(op::NDIFF, 0),
            ],
            "normalized difference forms must compile to compact op::NDIFF bytecode"
        );

        // Negative Sentinel-2 Collection 1 L2A BOA residuals stay bounded in [-1, 1] or yield NaN.
        assert!((compiled.eval_f64(&[-0.01, 0.009]) - (-1.0)).abs() < 1e-12);
        assert!((compiled.eval_f64(&[0.009, -0.01]) - 1.0).abs() < 1e-12);
        assert!(compiled.eval_f64(&[-0.02, -0.005]).is_nan());
        assert!(compiled.eval_f64(&[-0.01, 0.0]).is_nan());
        assert!(compiled.eval_f64(&[0.0, -0.01]).is_nan());
        assert!(compiled.eval_f64(&[0.0, 0.0]).is_nan());
        assert!(compiled.eval_f64(&[1e-7, 1e-7]).is_nan());

        // Non-finite inputs always yield NaN even if the other operand is positive.
        assert!(compiled.eval_f64(&[f64::NAN, 0.5]).is_nan());
        assert!(compiled.eval_f64(&[f64::NEG_INFINITY, 0.5]).is_nan());
        assert!(compiled.eval_f64(&[0.5, f64::INFINITY]).is_nan());

        // Exact positive reflectance parity.
        for (a, b) in [
            (0.6, 0.2),
            (0.2, 0.6),
            (0.35, 0.35),
            (0.5, 0.0),
            (0.0, 0.5),
            (0.82, 0.04),
        ] {
            let expected = (a - b) / (a + b);
            assert!(
                (compiled.eval_f64(&[a, b]) - expected).abs() < 1e-12,
                "positive parity mismatch for ({a}, {b})"
            );
        }
    }
}

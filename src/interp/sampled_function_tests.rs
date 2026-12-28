use super::*;
use torcular_syntax::lopdf::Stream;

#[test]
fn sampled_function_parses_and_interpolates() {
    let mut doc = Document::new();
    let samples: [u8; 6] = [255, 0, 0, 0, 128, 0];
    let stream_id = doc.add_object(Stream::new(
        dictionary! {
            "FunctionType" => 0,
            "BitsPerSample" => 8,
            "Domain" => vec![0.into(), 1.into()],
            "Range" => vec![0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()],
            "Size" => vec![2.into()],
        },
        samples.to_vec(),
    ));
    let function = parse_function(&doc, &Object::Reference(stream_id));
    let Some(function) = function else {
        panic!("sampled function failed to parse");
    };
    assert_eq!(function.eval(0.0), vec![1.0, 0.0, 0.0]);
    let half = function.eval(0.5);
    assert!((half[0] - 0.5).abs() < 0.01, "{half:?}");
    assert!((half[1] - 0.25).abs() < 0.01, "{half:?}");
    let end = function.eval(1.0);
    assert!((end[1] - 128.0 / 255.0).abs() < 0.01, "{end:?}");
}

#[test]
fn stitching_of_sampled_functions_evaluates() {
    let mut doc = Document::new();
    let a = doc.add_object(Stream::new(
        dictionary! {
            "FunctionType" => 0,
            "BitsPerSample" => 8,
            "Domain" => vec![0.into(), 1.into()],
            "Range" => vec![0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()],
            "Size" => vec![2.into()],
        },
        vec![255u8, 0, 0, 0, 128, 0],
    ));
    let b = doc.add_object(Stream::new(
        dictionary! {
            "FunctionType" => 0,
            "BitsPerSample" => 8,
            "Domain" => vec![0.into(), 1.into()],
            "Range" => vec![0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()],
            "Size" => vec![2.into()],
        },
        vec![0u8, 0, 255, 255, 0, 0],
    ));
    let stitch = parse_function(
        &doc,
        &Object::Dictionary(dictionary! {
            "FunctionType" => 3,
            "Domain" => vec![0.into(), 1.into()],
            "Bounds" => vec![0.5.into()],
            "Encode" => vec![0.into(), 1.into(), 0.into(), 1.into()],
            "Functions" => vec![Object::Reference(a), Object::Reference(b)],
        }),
    );
    let Some(stitch) = stitch else {
        panic!("stitching function failed to parse");
    };
    assert_eq!(stitch.eval(0.0), vec![1.0, 0.0, 0.0]);
    assert_eq!(stitch.eval(1.0), vec![1.0, 0.0, 0.0]);
    let mid = stitch.eval(0.25);
    assert!((mid[1] - 0.25).abs() < 0.02, "{mid:?}");
}

fn batch_executor(
    source: &str,
    inputs: usize,
    outputs: usize,
    input_data: &[f32],
) -> Option<Vec<f32>> {
    if source != "batch-test" {
        return None;
    }
    let count = input_data.len() / inputs;
    Some(std::iter::repeat_n(0.25f32, count * outputs).collect())
}

#[test]
fn direct_type4_sampled_shading_uses_batch_executor() {
    let mut doc = Document::new();
    let function = doc.add_object(Stream::new(
        dictionary! {
            "FunctionType" => 4,
            "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
            "Range" => vec![
                0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()
            ],
        },
        b"batch-test".to_vec(),
    ));
    let shading = dictionary! {
        "ShadingType" => 1,
        "ColorSpace" => "DeviceRGB",
        "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
        "Matrix" => vec![
            1.into(), 0.into(), 0.into(),
            1.into(), 0.into(), 0.into()
        ],
        "Function" => Object::Reference(function),
    };
    crate::set_type4_batch_executor(Some(batch_executor));
    let parsed = parse_shading(&doc, &shading, None).expect("shading parses");
    crate::set_type4_batch_executor(None);
    let ShadingKind::Sampled {
        pixels,
        width,
        height,
        ..
    } = parsed.kind
    else {
        panic!("expected sampled shading");
    };
    assert_eq!((width, height), (129, 129));
    assert!(
        pixels
            .chunks_exact(4)
            .all(|pixel| pixel == [64, 64, 64, 255]),
        "batch result was not used"
    );
}

#[test]
fn pathological_type4_shading_stops_at_wall_clock_deadline() {
    let mut doc = Document::new();
    let function = doc.add_object(Stream::new(
        dictionary! {
            "FunctionType" => 4,
            "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
            "Range" => vec![
                0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()
            ],
        },
        b"0 1 100000 { pop } for 0 0 0".to_vec(),
    ));
    let shading = dictionary! {
        "ShadingType" => 1,
        "ColorSpace" => "DeviceRGB",
        "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
        "Matrix" => vec![
            1.into(), 0.into(), 0.into(),
            1.into(), 0.into(), 0.into()
        ],
        "Function" => Object::Reference(function),
    };
    let deadline = web_time::Instant::now() + std::time::Duration::from_millis(5);
    let parsed = crate::with_content_deadline(Some(deadline), || {
        parse_shading(&doc, &shading, None)
    });
    assert!(parsed.is_none(), "pathological shading should time out");
}

#[test]
fn cumulative_type4_budget_stops_sampled_shading() {
    let mut doc = Document::new();
    let function = doc.add_object(Stream::new(
        dictionary! {
            "FunctionType" => 4,
            "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
            "Range" => vec![
                0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()
            ],
        },
        b"dup dup mul mul".to_vec(),
    ));
    let shading = dictionary! {
        "ShadingType" => 1,
        "ColorSpace" => "DeviceRGB",
        "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
        "Matrix" => vec![
            1.into(), 0.into(), 2.into(),
            1.into(), 0.into(), 2.into()
        ],
        "Function" => Object::Reference(function),
    };
    let _budget = crate::Type4StepBudget::enter(1_000);
    assert!(parse_shading(&doc, &shading, None).is_none());
}

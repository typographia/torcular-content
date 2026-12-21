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
        let function = parse_function(
            &doc,
            &Object::Reference(stream_id),
        );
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

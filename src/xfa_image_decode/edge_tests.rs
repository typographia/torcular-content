// Edge-case TIFF fixtures shared with xfa_image_decode.rs unit tests.

use super::*;

use torcular_xfa::layout::XfaImageFormat as F;

#[cfg(feature = "image-tiff")]
#[test]
fn tiff_predictor_tag_on_subsampled_ycbcr_is_ignored_like_libtiff() {
    let baseline = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/ycbcr420.tif"),
    )
    .expect("baseline 4:2:0");
    let predicted = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/ycbcr420_predictor.tif"),
    )
    .expect("predictor tag ignored for subsampled YCbCr");
    assert_eq!(baseline, predicted);
}

#[cfg(feature = "image-tiff")]
#[test]
fn tiff_fill_order_two_rgb_decodes_like_lsb_first() {
    let baseline = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/rgb.tif"),
    )
    .expect("baseline rgb");
    let reordered = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/rgb_fillorder2.tif"),
    )
    .expect("fill order 2 rgb");
    assert_eq!(baseline, reordered);
}

#[cfg(feature = "image-tiff")]
#[test]
fn tiff_planar_rgb_decodes_like_rgb_fixture() {
    let baseline = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/rgb.tif"),
    )
    .expect("baseline rgb");
    let planar = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/planar_rgb.tif"),
    )
    .expect("planar rgb");
    assert_eq!(baseline.samples, planar.samples);
    assert_eq!(baseline.width, planar.width);
    assert_eq!(baseline.height, planar.height);
}

#[cfg(feature = "image-tiff")]
#[test]
fn tiff_fill_order_two_gray16_matches_lsb_first() {
    let baseline = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/gray16.tif"),
    )
    .expect("baseline gray16");
    let reordered = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/gray16_fillorder2.tif"),
    )
    .expect("fill order 2 gray16");
    assert_eq!(baseline, reordered);
}

#[cfg(feature = "image-tiff")]
#[test]
fn tiff_icc_profile_tag_is_carried_on_the_decoded_raster() {
    let profile = include_bytes!("../../tests/fixtures/xfa_image/gray.icc");
    let decoded = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/gray8_icc.tif"),
    )
    .expect("tiff with icc");
    assert_eq!(decoded.icc.as_deref(), Some(&profile[..]));
    assert!(decoded.gray);
    assert_eq!((decoded.width, decoded.height), (2, 3));
}

#[cfg(feature = "image-tiff")]
#[test]
fn planar_rgba_cmyk_and_rgb16_decode() {
    let rgba = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/planar_rgba.tif"),
    )
    .expect("planar rgba");
    assert!(!rgba.gray);
    assert_eq!(
        rgba.samples,
        vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]
    );
    assert_eq!(rgba.alpha, Some(vec![255, 128, 255, 0]));

    let rgb16 = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/planar_rgb16.tif"),
    )
    .expect("planar rgb16");
    assert!(!rgb16.gray);
    assert_eq!(rgb16.samples, vec![0x12, 0x56, 0x9a, 0xde, 0xbe, 0xca]);
    assert_eq!(rgb16.alpha, None);

    let cmyk = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/planar_cmyk.tif"),
    )
    .expect("planar cmyk");
    assert!(!cmyk.gray);
    assert_eq!(cmyk.samples, vec![255, 255, 255, 0, 0, 0]);
    assert_eq!(cmyk.alpha, None);
}

#[cfg(feature = "image-tiff")]
#[test]
fn tiff_planar_subsampled_ycbcr_matches_interleaved() {
    let baseline = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/ycbcr420.tif"),
    )
    .expect("baseline 4:2:0");
    let planar = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/ycbcr420_planar.tif"),
    )
    .expect("planar 4:2:0");
    assert_eq!(baseline, planar);
    let predicted = decode_image(
        F::Tiff,
        include_bytes!("../../tests/fixtures/xfa_image/ycbcr420_planar_predictor.tif"),
    )
    .expect("planar predicted 4:2:0");
    assert_eq!(baseline, predicted);
}

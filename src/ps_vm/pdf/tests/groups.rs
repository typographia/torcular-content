use super::*;
use crate::ps_vm::{ContextRegisters, HostCommand, PageContent, RunOutcome, Vm, VmMode};
use torcular_syntax::lopdf::{dictionary, Dictionary, Stream};
use torcular_syntax::{Document, ObjectId};

fn page_with_group_dictionary(group: Dictionary) -> (Document, ObjectId) {
    page_with_group_dictionary_and_resources(group, dictionary! {})
}

fn page_with_group_dictionary_and_resources(
    group: Dictionary,
    resources: Dictionary,
) -> (Document, ObjectId) {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let content_id = document.add_object(Stream::new(dictionary! {}, b"0 0 10 10 re f".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => resources,
        "Group" => group,
    });
    document.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = document.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    document.trailer.set("Root", catalog_id);
    (document, page_id)
}

#[test]
fn gray_page_group_wraps_page_content_in_an_isolated_gray_group() {
    let (document, page_id) = page_with_group_dictionary(dictionary! {
        "S" => "Transparency",
        "CS" => "DeviceGray",
    });
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("page content");
    let bytes = content.encode().expect("encode page content");
    let decoded = PageContent::decode(&bytes).expect("decode page content");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore page content");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let commands = vm.host_commands();
    let names: Vec<&str> = commands
        .iter()
        .filter_map(HostCommand::opcode_name)
        .collect();
    assert_eq!(names.first(), Some(&"begin_group"));
    assert_eq!(names.last(), Some(&"end_group"));
    let begin = commands
        .iter()
        .find(|command| command.opcode_name() == Some("begin_group"))
        .expect("begin_group");
    assert_eq!(begin.args[0], 3.0);
    let begin_index = names
        .iter()
        .position(|name| *name == "begin_group")
        .expect("begin_group index");
    let fill_index = names
        .iter()
        .position(|name| *name == "fill")
        .expect("fill index");
    let end_index = names
        .iter()
        .rposition(|name| *name == "end_group")
        .expect("end_group index");
    assert!(begin_index < fill_index && fill_index < end_index);
}

#[test]
fn page_group_resolves_named_color_space_from_resources() {
    let (document, page_id) = page_with_group_dictionary_and_resources(
        dictionary! {
            "S" => "Transparency",
            "CS" => "CS1",
        },
        dictionary! {
            "ColorSpace" => dictionary! { "CS1" => "DeviceGray" },
        },
    );
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("page content");
    let bytes = content.encode().expect("encode page content");
    let decoded = PageContent::decode(&bytes).expect("decode page content");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore page content");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let begin = vm
        .host_commands()
        .iter()
        .find(|command| command.opcode_name() == Some("begin_group"))
        .expect("begin_group");
    assert_eq!(begin.args[0], 3.0);
}

#[test]
fn cmyk_and_knockout_page_groups_reject_to_fallback() {
    let (document, page_id) = page_with_group_dictionary(dictionary! {
        "S" => "Transparency",
        "CS" => "DeviceCMYK",
    });
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("cmyk page group");
    assert!(error.contains("DeviceCMYK"), "{error}");

    let knockout = dictionary! {
        "S" => "Transparency",
        "CS" => "DeviceGray",
        "K" => true,
    };
    let (document, page_id) = page_with_group_dictionary(knockout);
    let error = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect_err("knockout page group");
    assert!(error.contains("knockout"), "{error}");
}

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

fn page_begin_group_flags(document: &Document, page_id: ObjectId) -> f32 {
    let content = pdf_page_content(
        document,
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
    vm.host_commands()
        .iter()
        .find(|command| command.opcode_name() == Some("begin_group"))
        .expect("begin_group")
        .args[0]
}

#[test]
fn knockout_and_cmyk_page_groups_lower_with_group_flags() {
    let (document, page_id) = page_with_group_dictionary(dictionary! {
        "S" => "Transparency",
        "CS" => "DeviceCMYK",
    });
    assert_eq!(page_begin_group_flags(&document, page_id), 17.0);

    let (document, page_id) = page_with_group_dictionary(dictionary! {
        "S" => "Transparency",
        "CS" => "DeviceGray",
        "K" => true,
    });
    assert_eq!(page_begin_group_flags(&document, page_id), 11.0);
}

#[test]
fn icc_cmyk_page_group_carries_profile_metadata() {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let profile_id = document.add_object(Stream::new(dictionary! { "N" => 4 }, vec![0u8; 16]));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"0 0 10 10 re f".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Group" => dictionary! {
            "S" => "Transparency",
            "I" => true,
            "CS" => vec![Object::Name("ICCBased".into()), Object::Reference(profile_id)],
        },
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
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("ICC CMYK page group");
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
    assert_eq!(begin.args[0], 17.0);
    assert_eq!(begin.args[1], 1.0);
    assert_eq!(begin.args[2], 0.0);
    assert_eq!(begin.args[3], 0.0);
}

fn form_group_document(group: Dictionary, profile: Option<Vec<u8>>) -> (Document, ObjectId) {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let mut group = group;
    if let Some(profile) = profile {
        let profile_id = document.add_object(Stream::new(dictionary! { "N" => 4 }, profile));
        group.set(
            "CS",
            vec![
                Object::Name("ICCBased".into()),
                Object::Reference(profile_id),
            ],
        );
    }
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Group" => group,
        },
        b"0 0 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
    let page_id = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        "Contents" => content_id,
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) },
        },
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
fn form_group_knockout_and_cmyk_emit_flags_and_icc_rejects() {
    for (group, flags) in [
        (dictionary! { "S" => "Transparency", "K" => true }, 8.0),
        (
            dictionary! { "S" => "Transparency", "I" => true, "K" => true },
            9.0,
        ),
        (
            dictionary! {
                "S" => "Transparency",
                "I" => true,
                "CS" => "DeviceCMYK",
            },
            17.0,
        ),
    ] {
        let (document, page_id) = form_group_document(group, None);
        let content = pdf_page_content(
            &document,
            page_id,
            ContextRegisters::default(),
            VmMode::PostScript,
        )
        .expect("form group content");
        let bytes = content.encode().expect("encode form group");
        let decoded = PageContent::decode(&bytes).expect("decode form group");
        let mut vm = Vm::<()>::default();
        decoded.restore_vm(&mut vm).expect("restore form group");
        assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
        let begin = vm
            .host_commands()
            .iter()
            .find(|command| command.opcode_name() == Some("begin_group"))
            .expect("begin_group");
        assert_eq!(begin.args[0], flags);
    }

    let (document, page_id) = form_group_document(
        dictionary! {
            "S" => "Transparency",
            "I" => true,
        },
        Some(vec![0u8; 16]),
    );
    let content = pdf_page_content(
        &document,
        page_id,
        ContextRegisters::default(),
        VmMode::PostScript,
    )
    .expect("ICC CMYK form group");
    let bytes = content.encode().expect("encode form group");
    let decoded = PageContent::decode(&bytes).expect("decode form group");
    let mut vm = Vm::<()>::default();
    decoded.restore_vm(&mut vm).expect("restore form group");
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    let begin = vm
        .host_commands()
        .iter()
        .find(|command| command.opcode_name() == Some("begin_group"))
        .expect("begin_group");
    assert_eq!(begin.args[0], 17.0);
    assert_eq!(begin.args[1], 1.0);
}

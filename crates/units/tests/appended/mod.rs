//! Guests with core modules of a test's own added to them, after everything the component already
//! does: a way to give a guest something no compiler emits.

use wasmparser::{Parser, Payload};

/// Every section and module of a component, those of the modules in it too.
pub(crate) fn payloads(component: &[u8]) -> Vec<Payload<'_>> {
    Parser::new(0)
        .parse_all(component)
        .collect::<Result<_, _>>()
        .unwrap_or_else(|error| panic!("reading a component: {error}"))
}

/// `value` as the binary format writes a length, a count or an index: unsigned LEB128.
pub(crate) fn leb(mut value: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    loop {
        let [low, ..] = value.to_le_bytes();
        value >>= 7;
        if value == 0 {
            bytes.push(low & 0x7f);
            return bytes;
        }

        bytes.push(low | 0x80);
    }
}

/// A section of a module or a component: its id, the length of its content and the content.
pub(crate) fn section(id: u8, content: &[u8]) -> Vec<u8> {
    let mut bytes = vec![id];
    bytes.extend(leb(content.len()));
    bytes.extend_from_slice(content);
    bytes
}

/// `component` with `module` added `count` times, each instantiated once with no arguments when
/// the component is.
pub(crate) fn with_modules(component: &[u8], module: &[u8], count: u8) -> Vec<u8> {
    let first = payloads(component)
        .iter()
        .filter(|payload| matches!(payload, Payload::ModuleSection { .. }))
        .count();

    let mut appended = component.to_vec();
    for index in (first..).take(usize::from(count)) {
        // A core module section holding the module, then a core instance section with one
        // instantiation of it.
        appended.extend(section(1, module));
        let instance = [vec![1, 0], leb(index), vec![0]].concat();
        appended.extend(section(2, &instance));
    }

    appended
}

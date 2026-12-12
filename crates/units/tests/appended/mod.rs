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

/// `component` with `module` added `count` times, each instantiated once with no arguments when
/// the component is.
pub(crate) fn with_modules(component: &[u8], module: &[u8], count: u8) -> Vec<u8> {
    let modules = payloads(component)
        .iter()
        .filter(|payload| matches!(payload, Payload::ModuleSection { .. }))
        .count();
    // Lengths and indices below 128 are one byte each.
    let length = u8::try_from(module.len()).unwrap_or(u8::MAX);
    let first = u8::try_from(modules).unwrap_or(u8::MAX);
    assert!(
        length < 128 && first.saturating_add(count) < 128,
        "a module of {length} bytes after {first} others"
    );

    let mut component = component.to_vec();
    for index in (first..).take(usize::from(count)) {
        // A core module section holding the module, then a core instance section with one
        // instantiation of it.
        component.extend_from_slice(&[1, length]);
        component.extend_from_slice(module);
        component.extend_from_slice(&[2, 4, 1, 0, index, 0]);
    }

    component
}

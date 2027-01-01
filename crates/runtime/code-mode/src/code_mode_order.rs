use nanocode_tool_contracts::ToolDefinition;

pub fn sort_definitions(definitions: &mut [ToolDefinition]) {
    definitions.sort_by(|left, right| {
        let key = |name| {
            let (ns, bare) = namespace_and_name(name).map_or((None, name), |(n, b)| (Some(n), b));
            (ns, bare, name)
        };
        key(left.name()).cmp(&key(right.name()))
    });
}

pub(crate) fn namespace_and_name(name: &str) -> Option<(&str, &str)> {
    let (namespace, bare) = name.split_once("__")?;
    (!namespace.is_empty() && !bare.is_empty()).then_some((namespace, bare))
}

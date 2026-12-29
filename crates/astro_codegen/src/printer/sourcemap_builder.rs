use oxc_sourcemap::{SourceMap, SourceMapBuilder};
use oxc_syntax::line_terminator::{LS, PS, is_line_terminator};

pub(super) fn normalize(mut map: SourceMap, source: &str, path: &str) -> SourceMap {
    // JS counts Unicode separators as line breaks. Astro counts them as columns.
    if !source.contains([LS, PS]) {
        if map
            .get_source_content(0)
            .is_some_and(|text| text.len() != source.len())
        {
            map.set_source_contents(vec![Some(source)]);
        }
        return map;
    }
    let mut origin = (0, 0);
    let mut origins = vec![origin];
    let mut start = 0;
    for (i, c) in source.match_indices(is_line_terminator) {
        if c == "\r" && source[i..].starts_with("\r\n") {
            continue;
        }
        if c.starts_with([LS, PS]) {
            origin.1 += source[start..i].encode_utf16().count() as u32 + 1;
        } else {
            origin.0 += 1;
            origin.1 = 0;
        }
        origins.push(origin);
        start = i + c.len();
    }
    let mut out = SourceMapBuilder::default();
    let id = out.set_source_and_content(path, source);
    for token in map.get_source_view_tokens() {
        let (line, offset) = origins[token.get_src_line() as usize];
        let name = token.get_name().map(|name| out.add_name(name));
        out.add_token(
            token.get_dst_line(),
            token.get_dst_col(),
            line,
            offset + token.get_src_col(),
            Some(id),
            name,
        );
    }
    out.into_sourcemap()
}

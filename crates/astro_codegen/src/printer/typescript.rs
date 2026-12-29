//! Strip TypeScript after template lowering so semantic analysis sees the complete module.
use oxc_allocator::Allocator;
use oxc_ast::ast::Program;
use oxc_codegen::CodegenOptions;

pub(super) fn generate<'a>(
    allocator: &'a Allocator,
    mut program: Program<'a>,
    path: Option<&str>,
) -> (String, Option<oxc_sourcemap::SourceMap>) {
    let scoping = oxc_semantic::SemanticBuilder::new()
        .with_excess_capacity(2.0)
        .build(&program)
        .semantic
        .into_scoping();

    let options = oxc_transformer::TransformOptions {
        jsx: oxc_transformer::JsxOptions::disable(),
        ..Default::default()
    };
    let _ = oxc_transformer::Transformer::new(allocator, std::path::Path::new(""), &options)
        .build_with_scoping(scoping, &mut program);

    let codegen_options = CodegenOptions {
        single_quote: false,
        source_map_path: path.map(std::path::PathBuf::from),
        ..CodegenOptions::default()
    };
    let result = oxc_codegen::Codegen::new()
        .with_options(codegen_options)
        .build(&program);
    (result.code, result.map)
}

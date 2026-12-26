//! What oxc makes of a module that `QuickJS` cannot take as it is written: types and JSX, and
//! what the engine has no syntax for, which is decorators and `accessor`.

use std::path::Path;

use ferrijs::ScriptError;
use oxc::allocator::Allocator;
use oxc::ast::ast::{
  AccessorProperty, Argument, BindingIdentifier, Decorator, Expression, IdentifierName, ImportDeclarationSpecifier,
  ImportOrExportKind, ModuleExportName, Program, Statement,
};
use oxc::ast::builder::AstBuilder;
use oxc::ast_visit::{VisitJs, walk_js};
use oxc::semantic::SemanticBuilder;
use oxc::span::SPAN;
use oxc::transformer::{TransformOptions, Transformer};

/// The runtime's module of what lowered syntax calls. oxc would have each function in a
/// module of its own.
const HELPERS: &str = ferrijs::modules::LOWERED;
const HELPER_PREFIX: &str = "/helpers/";

/// Whether `word` is anywhere in a module but in its comments, which may well say more
/// about syntax than there is of it.
pub(crate) fn mentions(program: &Program<'_>, source: &str, word: &str) -> bool {
  memchr::memmem::find_iter(source.as_bytes(), word).any(|at| {
    let before = program
      .comments
      .partition_point(|comment| comment.span.start as usize <= at);
    let last = before
      .checked_sub(1)
      .map(|index| program.comments[index].span.end as usize);
    last.is_none_or(|end| end <= at)
  })
}

/// Whether a JavaScript module, which is otherwise compiled as it is, has syntax to lower.
pub(crate) fn needs_lowering(program: &Program<'_>, source: &str) -> bool {
  if !mentions(program, source, "@") && !mentions(program, source, "accessor") {
    return false;
  }
  let mut found = Lowered(false);
  found.visit_program(program);
  found.0
}

struct Lowered(bool);

impl<'a> VisitJs<'a> for Lowered {
  fn visit_decorator(&mut self, _: &Decorator<'a>) {
    self.0 = true;
  }

  fn visit_accessor_property(&mut self, _: &AccessorProperty<'a>) {
    self.0 = true;
  }

  fn visit_statement(&mut self, statement: &Statement<'a>) {
    if !self.0 {
      walk_js::walk_statement(self, statement);
    }
  }
}

/// Make plain JavaScript of `program`, the module at `path`.
pub(crate) fn transform<'a>(
  program: &mut Program<'a>,
  allocator: &'a Allocator,
  path: &Path,
) -> Result<(), ScriptError> {
  let refused = |stage: &str, messages: Vec<String>| {
    ScriptError::internal(format!("oxc {stage} `{}`: {}", path.display(), messages.join("; ")))
  };
  let semantic = SemanticBuilder::new()
    .with_excess_capacity(2.0)
    .with_enum_eval(true)
    .build(program);
  if !semantic.diagnostics.is_empty() {
    let messages = semantic.diagnostics.iter().map(ToString::to_string).collect();
    return Err(refused("semantic", messages));
  }
  let mut options = TransformOptions::default();
  options.decorator.lower = Some(true);
  options.helper_loader.module_name = HELPERS.into();
  let transformed =
    Transformer::new(allocator, path, &options).build_with_scoping(semantic.semantic.into_scoping(), program);
  if !transformed.diagnostics.is_empty() {
    let messages = transformed.diagnostics.iter().map(ToString::to_string).collect();
    return Err(refused("transform", messages));
  }
  share_helpers(program, allocator);
  Ok(())
}

fn helper(specifier: &str) -> Option<&str> {
  specifier.strip_prefix(HELPERS)?.strip_prefix(HELPER_PREFIX)
}

/// Take each helper by name from the one module that has them all.
fn share_helpers<'a>(program: &mut Program<'a>, allocator: &'a Allocator) {
  let builder = AstBuilder::from_program(allocator, program);
  for statement in &mut program.body {
    match statement {
      // `import _x from "<module>/helpers/x"`
      Statement::ImportDeclaration(import) => {
        let Some(name) = import.source.value.as_str().and_then(helper) else {
          continue;
        };
        let name = allocator.alloc_str(name);
        for specifier in import.specifiers.iter_mut().flatten() {
          if let ImportDeclarationSpecifier::ImportDefaultSpecifier(default) = specifier {
            let imported = ModuleExportName::new_identifier_name(SPAN, name, &builder);
            let local = BindingIdentifier::new(SPAN, default.local.name, &builder);
            *specifier = ImportDeclarationSpecifier::new_import_specifier(
              SPAN,
              imported,
              local,
              ImportOrExportKind::Value,
              &builder,
            );
          }
        }
        import.source.value = HELPERS.into();
        import.source.raw = None;
      },
      // `var _x = require("<module>/helpers/x")`
      Statement::VariableDeclaration(variables) => {
        for variable in &mut variables.declarations {
          let Some(Expression::CallExpression(call)) = &mut variable.init else {
            continue;
          };
          let Some(Argument::StringLiteral(specifier)) = call.arguments.first_mut() else {
            continue;
          };
          let Some(name) = specifier.value.as_str().and_then(helper) else {
            continue;
          };
          let name = IdentifierName::new(SPAN, allocator.alloc_str(name), &builder);
          specifier.value = HELPERS.into();
          specifier.raw = None;
          variable.init = variable
            .init
            .take()
            .map(|call| Expression::new_static_member_expression(SPAN, call, name, false, &builder));
        }
      },
      _ => {},
    }
  }
}

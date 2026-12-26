//! `import { x } from 'm'; export { x }`, written as `export { x } from 'm'`.
//!
//! To the specification the two are one export of the binding in `m`. `QuickJS` takes
//! the first for a binding of the module's own, so a module that has `export *` from
//! two that pass on the same import finds the name ambiguous and leaves it out.

use oxc::allocator::{Allocator, Vec as ArenaVec};
use oxc::ast::ast::{
  ExportFromDeclaration, ExportSpecifier, IdentifierName, ImportDeclarationSpecifier, ImportOrExportKind,
  ModuleExportName, Program, Statement, StringLiteral,
};
use oxc::ast::builder::AstBuilder;
use oxc::span::SPAN;
use rustc_hash::FxHashMap;

/// By its name here: what is imported, and from where.
type Imported = FxHashMap<String, (String, String)>;

fn imported(program: &Program<'_>) -> Imported {
  let mut found = Imported::default();
  for statement in &program.body {
    let Statement::ImportDeclaration(import) = statement else {
      continue;
    };
    if import.import_kind.is_type() || import.phase.is_some() || import.with_clause.is_some() {
      continue;
    }
    let Some(source) = import.source.value.as_str() else {
      continue;
    };
    for specifier in import.specifiers.iter().flatten() {
      let (name, local) = match specifier {
        ImportDeclarationSpecifier::ImportSpecifier(one) if !one.import_kind.is_type() => {
          (name_of(&one.imported), &one.local)
        },
        ImportDeclarationSpecifier::ImportDefaultSpecifier(one) => (Some("default"), &one.local),
        _ => continue,
      };
      if let Some(name) = name {
        found.insert(local.name.to_string(), (name.to_owned(), source.to_owned()));
      }
    }
  }
  found
}

fn name_of<'n>(name: &'n ModuleExportName<'_>) -> Option<&'n str> {
  match name {
    ModuleExportName::IdentifierName(name) => Some(name.name.as_str()),
    ModuleExportName::IdentifierReference(name) => Some(name.name.as_str()),
    ModuleExportName::StringLiteral(name) => name.value.as_str(),
  }
}

fn passed_on<'i>(specifier: &ExportSpecifier<'_>, imported: &'i Imported) -> Option<&'i (String, String)> {
  let ModuleExportName::IdentifierReference(local) = &specifier.local else {
    return None;
  };
  if specifier.export_kind.is_type() {
    return None;
  }
  imported.get(local.name.as_str())
}

/// Whether the module exports an import by a list of its own.
pub(crate) fn has_any(program: &Program<'_>) -> bool {
  let mut names = None;
  program.body.iter().any(|statement| match statement {
    Statement::ExportNamedDeclaration(export) if !export.export_kind.is_type() && !export.specifiers.is_empty() => {
      let names = names.get_or_insert_with(|| imported(program));
      export.specifiers.iter().any(|one| passed_on(one, names).is_some())
    },
    _ => false,
  })
}

/// Move each such export to a statement that names the module, at the end, where it
/// changes neither a line nor the order the modules are asked for in.
pub(crate) fn rewrite<'a>(program: &mut Program<'a>, allocator: &'a Allocator) {
  if !has_any(program) {
    return;
  }
  let names = imported(program);
  let builder = AstBuilder::from_program(allocator, program);
  let mut moved = Vec::new();
  for statement in &mut program.body {
    let Statement::ExportNamedDeclaration(export) = statement else {
      continue;
    };
    if export.export_kind.is_type() {
      continue;
    }
    export.specifiers.retain_mut(|specifier| {
      let Some((name, source)) = passed_on(specifier, &names) else {
        return true;
      };
      let local = if oxc::syntax::identifier::is_identifier_name(name) {
        ModuleExportName::IdentifierName(IdentifierName::new(SPAN, allocator.alloc_str(name), &builder))
      } else {
        ModuleExportName::StringLiteral(StringLiteral::new(SPAN, allocator.alloc_str(name), None, &builder))
      };
      let blank = ModuleExportName::IdentifierName(IdentifierName::new(SPAN, "x", &builder));
      let exported = std::mem::replace(&mut specifier.exported, blank);
      let one = ExportSpecifier::new(SPAN, local, exported, ImportOrExportKind::Value, &builder);
      let source = StringLiteral::new(SPAN, allocator.alloc_str(source), None, &builder);
      moved.push(ExportFromDeclaration::boxed(
        SPAN,
        ArenaVec::from_iter_in([one], &allocator),
        source,
        ImportOrExportKind::Value,
        None,
        &builder,
      ));
      false
    });
  }
  program
    .body
    .extend(moved.into_iter().map(Statement::ExportFromDeclaration));
}

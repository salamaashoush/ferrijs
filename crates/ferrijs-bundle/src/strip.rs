//! Erase a TypeScript module's types in place, without a transform.
//!
//! Every erased character becomes a space, so each token that is left keeps
//! its line and column: the result needs no generated source map, and the
//! semantic analysis, transform and printing it replaces are most of what
//! compiling a TypeScript module costs before `QuickJS` sees it.
//!
//! Erasing is only right for syntax with no runtime meaning, and only where
//! what remains parses as it did. [`strip_types`] answers `None` for
//! anything else (an `enum`, a parameter property, an import no value uses)
//! and the caller runs the transform.
//!
//! Automatic semicolons are the trap: `a as T` before a line starting with
//! `(` is two statements, and `a` alone there is a call. Wherever erased
//! text ended a statement, or began one, its first character becomes `;`.

use oxc::ast::ast::{
  AccessorProperty, ArrowFunctionExpression, BindingIdentifier, CallExpression, CatchParameter, Class, ClassElement,
  Declaration, Decorator, ExportDefaultDeclarationKind, FormalParameter, FormalParameterRest, Function,
  IdentifierReference, ImportDeclarationSpecifier, MethodDefinition, MethodDefinitionType, ModuleExportName,
  NewExpression, Program, PropertyDefinition, PropertyDefinitionType, Statement, TSAsExpression,
  TSInstantiationExpression, TSNonNullExpression, TSSatisfiesExpression, TSTypeAnnotation, TSTypeAssertion,
  TaggedTemplateExpression, VariableDeclarator,
};
use oxc::ast_visit::{VisitJs, walk_js};
use oxc::span::{GetSpan, Span};
use oxc::syntax::scope::ScopeFlags;
use rustc_hash::{FxHashMap, FxHashSet};

/// `source` with its types blanked, or `None` when that would not mean what
/// the TypeScript transform makes of it.
pub(crate) fn strip_types(program: &Program<'_>, source: &str) -> Option<String> {
  let mut eraser = Eraser {
    source,
    ..Eraser::default()
  };
  eraser.visit_program(program);
  if eraser.unsupported || !eraser.module_bindings_are_values(program) {
    return None;
  }
  Some(eraser.finish())
}

struct Erased {
  start: u32,
  end: u32,
  semicolon: bool,
}

#[derive(Default)]
struct Eraser<'s> {
  source: &'s str,
  erased: Vec<Erased>,
  unsupported: bool,
  /// Where the innermost statement begins.
  statement: u32,
  imported: FxHashSet<String>,
  referenced: FxHashSet<String>,
  bound: FxHashMap<String, u32>,
}

impl Eraser<'_> {
  fn erase(&mut self, start: u32, end: u32) {
    self.erased.push(Erased {
      start,
      end,
      semicolon: false,
    });
  }

  /// Erase text that a statement or class member began with.
  fn erase_leading(&mut self, start: u32, end: u32) {
    self.erased.push(Erased {
      start,
      end,
      semicolon: true,
    });
  }

  fn erase_annotation(&mut self, annotation: Option<&TSTypeAnnotation<'_>>) {
    if let Some(annotation) = annotation {
      if self.source.as_bytes().get(annotation.span.start as usize) != Some(&b':') {
        self.unsupported = true;
      }
      self.erase(annotation.span.start, annotation.span.end);
    }
  }

  /// The first position at or after `at` that is neither space nor comment.
  fn token(&self, mut at: u32) -> u32 {
    loop {
      let rest = &self.source[at as usize..];
      let trimmed = rest.trim_start();
      at += to_u32(rest.len() - trimmed.len());
      let comment = if trimmed.starts_with("//") {
        trimmed.find(['\n', '\r', '\u{2028}', '\u{2029}'])
      } else if trimmed.starts_with("/*") {
        trimmed.find("*/").map(|end| end + 2)
      } else {
        return at;
      };
      let Some(length) = comment else {
        return to_u32(self.source.len());
      };
      at += to_u32(length);
    }
  }

  fn word(&self, at: u32) -> &str {
    let rest = &self.source[at as usize..];
    let end = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());
    &rest[..end]
  }

  /// Erase the `?` or `!` that follows a name ending at `at`.
  fn erase_mark(&mut self, at: u32, computed: bool) {
    let mut at = self.token(at);
    if computed && self.source[at as usize..].starts_with(']') {
      at = self.token(at + 1);
    }
    if self.source[at as usize..].starts_with(['?', '!']) {
      self.erase(at, at + 1);
    } else {
      self.unsupported = true;
    }
  }

  /// Erase the modifiers only TypeScript has between a member's start and
  /// its name.
  fn erase_modifiers(&mut self, member: Span, name: u32) {
    let mut at = self.token(member.start);
    while at < name {
      let word = self.word(at);
      let end = at + to_u32(word.len());
      match word {
        "public" | "private" | "protected" | "readonly" | "override" => {
          if at == member.start {
            self.erase_leading(at, end);
          } else {
            self.erase(at, end);
          }
        },
        "static" | "async" | "get" | "set" => {},
        _ => return,
      }
      at = self.token(end);
    }
  }

  /// End a statement or field that ended in erased text with a semicolon.
  fn terminate(&mut self, span: Span) {
    if let Some(last) = self.erased.iter_mut().rev().find(|erased| erased.end == span.end) {
      last.semicolon = true;
    }
  }

  fn spans_lines(&self, span: Span) -> bool {
    span
      .source_text(self.source)
      .contains(['\n', '\r', '\u{2028}', '\u{2029}'])
  }

  /// Whether `statement` is only types, the whole of which goes.
  fn is_erasable(&mut self, statement: &Statement<'_>) -> bool {
    match statement {
      Statement::ImportDeclaration(import) => {
        import.import_kind.is_type()
          || import.specifiers.as_ref().is_some_and(|specifiers| {
            !specifiers.is_empty()
              && specifiers
                .iter()
                .all(|item| matches!(item, ImportDeclarationSpecifier::ImportSpecifier(s) if s.import_kind.is_type()))
          })
      },
      Statement::ExportNamedDeclaration(export) => export.export_kind.is_type(),
      Statement::ExportFromDeclaration(export) => {
        export.export_kind.is_type()
          || (!export.specifiers.is_empty() && export.specifiers.iter().all(|item| item.export_kind.is_type()))
      },
      Statement::ExportAllDeclaration(export) => export.export_kind.is_type(),
      Statement::ExportDeclaration(export) => self.is_type_declaration(&export.declaration),
      Statement::ExportDefaultDeclaration(export) => match &export.declaration {
        ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => true,
        ExportDefaultDeclarationKind::FunctionDeclaration(function) => function.body.is_none(),
        _ => false,
      },
      _ => statement
        .as_declaration()
        .is_some_and(|declaration| self.is_type_declaration(declaration)),
    }
  }

  fn is_type_declaration(&mut self, declaration: &Declaration<'_>) -> bool {
    match declaration {
      Declaration::TSTypeAliasDeclaration(_)
      | Declaration::TSInterfaceDeclaration(_)
      | Declaration::TSExternalModuleDeclaration(_)
      | Declaration::TSGlobalDeclaration(_) => true,
      Declaration::VariableDeclaration(it) => it.declare,
      Declaration::FunctionDeclaration(it) => it.declare || it.body.is_none(),
      Declaration::ClassDeclaration(it) => it.declare,
      Declaration::TSEnumDeclaration(it) if it.declare => true,
      Declaration::TSNamespaceDeclaration(it) if it.declare => true,
      Declaration::TSEnumDeclaration(_)
      | Declaration::TSNamespaceDeclaration(_)
      | Declaration::TSImportEqualsDeclaration(_) => {
        self.unsupported = true;
        false
      },
    }
  }

  /// Erase the specifier at `span` with the comma after it.
  fn erase_specifier(&mut self, span: Span) {
    let after = self.token(span.end);
    let comma = self.source[after as usize..].starts_with(',');
    self.erase(span.start, if comma { after + 1 } else { span.end });
  }

  /// Whether every name the module imports or exports is certainly a value.
  /// TypeScript drops an import nothing uses as one, along with the export
  /// of a type; telling a shadowed use from a real one takes the semantic
  /// analysis this path is there to skip.
  fn module_bindings_are_values(&self, program: &Program<'_>) -> bool {
    let imports_used = self
      .imported
      .iter()
      .all(|name| self.referenced.contains(name) && !self.bound.contains_key(name));
    if !imports_used {
      return false;
    }
    let mut exported = Vec::new();
    for statement in &program.body {
      match statement {
        Statement::ExportNamedDeclaration(export) if !export.export_kind.is_type() => {
          for item in export.specifiers.iter().filter(|item| !item.export_kind.is_type()) {
            match &item.local {
              ModuleExportName::IdentifierReference(local) => exported.push(local.name.as_str()),
              ModuleExportName::IdentifierName(local) => exported.push(local.name.as_str()),
              ModuleExportName::StringLiteral(_) => return false,
            }
          }
        },
        Statement::ExportDefaultDeclaration(export) => {
          if let ExportDefaultDeclarationKind::Identifier(local) = &export.declaration {
            exported.push(local.name.as_str());
          }
        },
        _ => {},
      }
    }
    if exported.is_empty() {
      return true;
    }
    let mut values = FxHashSet::default();
    for statement in &program.body {
      let declaration = match statement {
        Statement::ExportDeclaration(export) => Some(&export.declaration),
        _ => statement.as_declaration(),
      };
      if let Some(declaration) = declaration {
        crate::oxc_graph::collect_decl_names(declaration, &mut values);
      }
    }
    exported.iter().all(|name| values.contains(*name))
  }

  fn finish(mut self) -> String {
    self.erased.sort_unstable_by_key(|erased| (erased.start, erased.end));
    let mut out = String::with_capacity(self.source.len());
    let mut at = 0usize;
    for erased in &self.erased {
      let (start, end) = (erased.start as usize, erased.end as usize);
      if end <= at {
        continue;
      }
      let start = start.max(at);
      out.push_str(&self.source[at..start]);
      let mut semicolon = erased.semicolon;
      for c in self.source[start..end].chars() {
        out.push(match c {
          '\n' | '\r' | '\u{2028}' | '\u{2029}' => c,
          _ if std::mem::take(&mut semicolon) => ';',
          _ => ' ',
        });
      }
      at = end;
    }
    out.push_str(&self.source[at..]);
    out
  }
}

fn to_u32(length: usize) -> u32 {
  // The parser refuses a source longer than `u32::MAX`.
  u32::try_from(length).unwrap_or(u32::MAX)
}

impl<'a> VisitJs<'a> for Eraser<'_> {
  fn visit_statement(&mut self, it: &Statement<'a>) {
    if self.unsupported {
      return;
    }
    let span = it.span();
    if self.is_erasable(it) {
      self.erase_leading(span.start, span.end);
      return;
    }
    match it {
      Statement::ImportDeclaration(import) => {
        for item in import.specifiers.iter().flatten() {
          match item {
            ImportDeclarationSpecifier::ImportSpecifier(s) if s.import_kind.is_type() => self.erase_specifier(s.span),
            _ => {
              self.imported.insert(item.local().name.to_string());
            },
          }
        }
        // `import {} from` is dropped or kept by rules of its own.
        self.unsupported |= import.specifiers.as_ref().is_some_and(|items| items.is_empty());
        return;
      },
      Statement::ExportNamedDeclaration(export) => {
        for item in export.specifiers.iter().filter(|item| item.export_kind.is_type()) {
          self.erase_specifier(item.span);
        }
        return;
      },
      Statement::ExportFromDeclaration(export) => {
        for item in export.specifiers.iter().filter(|item| item.export_kind.is_type()) {
          self.erase_specifier(item.span);
        }
        return;
      },
      Statement::TSExportAssignment(_) | Statement::TSNamespaceExportDeclaration(_) => {
        self.unsupported = true;
        return;
      },
      _ => {},
    }
    self.statement = span.start;
    walk_js::walk_statement(self, it);
    if matches!(
      it,
      Statement::ExpressionStatement(_)
        | Statement::ReturnStatement(_)
        | Statement::ThrowStatement(_)
        | Statement::VariableDeclaration(_)
        | Statement::ExportDeclaration(_)
        | Statement::ExportDefaultDeclaration(_)
    ) {
      self.terminate(span);
    }
  }

  fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
    self.referenced.insert(it.name.to_string());
  }

  fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
    *self.bound.entry(it.name.to_string()).or_default() += 1;
  }

  fn visit_decorator(&mut self, _it: &Decorator<'a>) {
    self.unsupported = true;
  }

  fn visit_ts_as_expression(&mut self, it: &TSAsExpression<'a>) {
    walk_js::walk_ts_as_expression(self, it);
    self.erase(it.expression.span().end, it.span.end);
  }

  fn visit_ts_satisfies_expression(&mut self, it: &TSSatisfiesExpression<'a>) {
    walk_js::walk_ts_satisfies_expression(self, it);
    self.erase(it.expression.span().end, it.span.end);
  }

  fn visit_ts_non_null_expression(&mut self, it: &TSNonNullExpression<'a>) {
    walk_js::walk_ts_non_null_expression(self, it);
    self.erase(it.expression.span().end, it.span.end);
  }

  fn visit_ts_instantiation_expression(&mut self, it: &TSInstantiationExpression<'a>) {
    walk_js::walk_ts_instantiation_expression(self, it);
    self.erase(it.expression.span().end, it.span.end);
  }

  /// `<T>x`: what follows moves to where an expression began, and
  /// `() => <T>{}` would become a block.
  fn visit_ts_type_assertion(&mut self, _it: &TSTypeAssertion<'a>) {
    self.unsupported = true;
  }

  fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
    walk_js::walk_call_expression(self, it);
    if let Some(arguments) = &it.type_arguments {
      self.erase(arguments.span.start, arguments.span.end);
    }
  }

  fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
    walk_js::walk_new_expression(self, it);
    if let Some(arguments) = &it.type_arguments {
      self.erase(arguments.span.start, arguments.span.end);
      // `new A<T>` with no parentheses, before a line that opens one.
      self.unsupported |= arguments.span.end == it.span.end;
    }
  }

  fn visit_tagged_template_expression(&mut self, it: &TaggedTemplateExpression<'a>) {
    walk_js::walk_tagged_template_expression(self, it);
    if let Some(arguments) = &it.type_arguments {
      self.erase(arguments.span.start, arguments.span.end);
    }
  }

  fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
    walk_js::walk_variable_declarator(self, it);
    if it.definite {
      self.erase_mark(it.id.span().end, false);
    }
    self.erase_annotation(it.type_annotation.as_deref());
  }

  fn visit_catch_parameter(&mut self, it: &CatchParameter<'a>) {
    walk_js::walk_catch_parameter(self, it);
    self.erase_annotation(it.type_annotation.as_deref());
  }

  fn visit_formal_parameter(&mut self, it: &FormalParameter<'a>) {
    // A parameter property assigns to `this`.
    self.unsupported |= it.accessibility.is_some() || it.readonly || it.r#override;
    walk_js::walk_formal_parameter(self, it);
    if it.optional {
      self.erase_mark(it.pattern.span().end, false);
    }
    self.erase_annotation(it.type_annotation.as_deref());
  }

  fn visit_formal_parameter_rest(&mut self, it: &FormalParameterRest<'a>) {
    walk_js::walk_formal_parameter_rest(self, it);
    self.erase_annotation(it.type_annotation.as_deref());
  }

  fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
    walk_js::walk_function(self, it, flags);
    if let Some(parameters) = &it.type_parameters {
      self.erase(parameters.span.start, parameters.span.end);
    }
    if let Some(this) = &it.this_param {
      self.erase_specifier(this.span);
    }
    self.erase_annotation(it.return_type.as_deref());
  }

  fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
    walk_js::walk_arrow_function_expression(self, it);
    // No line may break between `async` or `return` and the parameters, or
    // between those and the arrow.
    if let Some(parameters) = &it.type_parameters {
      self.unsupported |= self.spans_lines(parameters.span);
      self.erase(parameters.span.start, parameters.span.end);
    }
    if let Some(returned) = &it.return_type {
      self.unsupported |= self.spans_lines(returned.span);
    }
    self.erase_annotation(it.return_type.as_deref());
  }

  fn visit_class(&mut self, it: &Class<'a>) {
    if it.r#abstract {
      let end = it.span.start + to_u32("abstract".len());
      if self.word(it.span.start) != "abstract" {
        self.unsupported = true;
      } else if it.span.start == self.statement {
        self.erase_leading(it.span.start, end);
      } else {
        self.erase(it.span.start, end);
      }
    }
    walk_js::walk_class(self, it);
    if let Some(parameters) = &it.type_parameters {
      self.erase(parameters.span.start, parameters.span.end);
    }
    if let Some(arguments) = it
      .heritage
      .as_ref()
      .and_then(|heritage| heritage.type_arguments.as_ref())
    {
      self.erase(arguments.span.start, arguments.span.end);
    }
    if let Some(last) = it.implements.last() {
      let before = [
        it.heritage.as_ref().map(|heritage| heritage.span().end),
        it.type_parameters.as_ref().map(|parameters| parameters.span.end),
        it.id.as_ref().map(|id| id.span.end),
      ];
      match before.into_iter().flatten().next().map(|end| self.token(end)) {
        Some(clause) if self.word(clause) == "implements" => self.erase(clause, last.span.end),
        _ => self.unsupported = true,
      }
    }
  }

  fn visit_class_element(&mut self, it: &ClassElement<'a>) {
    let types_only = match it {
      ClassElement::TSIndexSignature(_) => true,
      ClassElement::MethodDefinition(method) => {
        method.r#type == MethodDefinitionType::TSAbstractMethodDefinition || method.value.body.is_none()
      },
      ClassElement::PropertyDefinition(property) => {
        property.declare || property.r#type == PropertyDefinitionType::TSAbstractPropertyDefinition
      },
      ClassElement::StaticBlock(_) | ClassElement::AccessorProperty(_) => false,
    };
    if types_only {
      let span = it.span();
      self.erase_leading(span.start, span.end);
    } else {
      walk_js::walk_class_element(self, it);
    }
  }

  fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
    self.unsupported |= !it.decorators.is_empty();
    walk_js::walk_method_definition(self, it);
    if it.r#override || it.accessibility.is_some() {
      self.erase_modifiers(it.span, it.key.span().start);
    }
    if it.optional {
      self.erase_mark(it.key.span().end, true);
    }
  }

  fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
    self.unsupported |= !it.decorators.is_empty();
    walk_js::walk_property_definition(self, it);
    if it.r#override || it.readonly || it.accessibility.is_some() {
      self.erase_modifiers(it.span, it.key.span().start);
    }
    if it.optional || it.definite {
      self.erase_mark(it.key.span().end, true);
    }
    self.erase_annotation(it.type_annotation.as_deref());
    self.terminate(it.span);
  }

  fn visit_accessor_property(&mut self, _it: &AccessorProperty<'a>) {
    self.unsupported = true;
  }
}

#[cfg(test)]
mod tests {
  use oxc::allocator::Allocator;
  use oxc::codegen::{Codegen, CodegenOptions, CommentOptions};
  use oxc::parser::Parser;
  use oxc::span::SourceType;

  use super::strip_types;

  fn print(program: &oxc::ast::ast::Program<'_>) -> String {
    let options = CodegenOptions {
      comments: CommentOptions::disabled(),
      ..CodegenOptions::default()
    };
    let code = Codegen::new().with_options(options).build(program).code;
    // Empty statements are the separators, and `export {}` only marks a module.
    let lines = code.lines().filter(|line| !matches!(line.trim(), ";" | "export {};"));
    lines.collect::<Vec<_>>().join("\n")
  }

  fn strip(source: &str) -> Option<String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::ts()).parse();
    assert!(parsed.diagnostics.is_empty(), "{source}: {:?}", parsed.diagnostics);
    strip_types(&parsed.program, source)
  }

  fn reprint(javascript: &str) -> Result<String, String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, javascript, SourceType::mjs()).parse();
    if parsed.diagnostics.is_empty() {
      Ok(print(&parsed.program))
    } else {
      Err(format!("{:?}", parsed.diagnostics))
    }
  }

  /// The stripped module is the transform's, and every line keeps its length.
  fn check(source: &str) -> Result<bool, String> {
    let Some(stripped) = strip(source) else {
      return Ok(false);
    };
    let lengths = |text: &str| text.split('\n').map(|line| line.chars().count()).collect::<Vec<_>>();
    if lengths(source) != lengths(&stripped) {
      return Err("a line changed length".into());
    }
    let transformed = crate::transpile_ts(source, "module.ts").map_err(|error| error.message)?;
    let (ours, theirs) = (
      reprint(&stripped).map_err(|error| format!("{error}\n{stripped}"))?,
      reprint(&transformed)?,
    );
    if ours == theirs {
      Ok(true)
    } else {
      Err(format!("--- stripped\n{ours}\n--- transformed\n{theirs}"))
    }
  }

  #[test]
  fn erases_what_the_transform_erases() {
    for source in [
      "let a: number = 1, b!: string, c: Array<{ x: 1 }> = [];",
      "const f = <T,>(a: T, b?: number, ...rest: T[]): T => a;",
      "function g<T extends object>(this: Window, a: T): asserts a is T {}",
      "function g(this: Window) {}\nfunction h(this: Window, ...r: any[]) {}",
      "function over(a: string): void;\nfunction over(a: number): void;\nfunction over(a: any) {}",
      "type A = 1; interface B { x: A }\ndeclare const c: A; declare function d(): void;\ndeclare module 'x' {}\ndeclare global { interface Window {} }",
      "export type A = 1; export interface B {}\nexport declare const c: A;\nexport default interface D {}",
      "abstract class A<T> extends B<T> implements C, D<T> { abstract m(): void; abstract p: T; [k: string]: any }\nclass B<T> {}",
      "export abstract class A {}\nexport default abstract class B {}",
      "class A { private x = 1; static readonly y?: string; protected static async m?(): Promise<void> {} declare z: 1; override get w(): 1 { return 1 } }\nexport { A };",
      "class A { constructor(a: string); constructor(a: any) {} public ['k'](): void {} readonly 'q': 1 = 1; #p!: number; }",
      "import type { A } from 'a'; import { type B, c, type D } from 'b'; import { type E } from 'e'; import d, { type F } from 'f'; c(d);",
      "const q = 1; export { q, type Q }; type Q = 1; export type { Q as R }; export { type S } from 's'; export { type T, u } from 't'; export type * from 'v';",
      "const x = (y as any).z!.w satisfies T; const y = f<string>(x)!; new Map<string, number>(); tag<string>`a`;",
      "(x as any) = 1; x! += 1; [y as any] = [1]; for (const k of z as string[]) {}",
      "try {} catch (e: unknown) {}\nconst i = a < b, j = f<T>;",
      "const s = `a${b as string}c`; const o = { m<T>(a: T): T { return a }, async *g(): AsyncGenerator<1> {} };",
      "const é = 1 as /* ü 🚲 */ number; const after = é;",
    ] {
      assert_eq!(check(source), Ok(true), "{source}");
    }
  }

  #[test]
  fn keeps_statements_apart_where_a_type_was_their_end_or_start() {
    for source in [
      "a as T\n(b)",
      "a!\n[b]",
      "new A<T>\n(b)",
      "a satisfies T\n`x`",
      "let a: T\n(b)",
      "const f = () => a as T\n(b)",
      "const g = j<T>\n(b)",
      "function f() { return a as T\n(b) }",
      "export const a = b as T\n[c]",
      "export default a as T\n(b); var a",
      "a\ntype X = 1\n(b)",
      "a\ninterface X {}\n[b]",
      "a\ndeclare const c: 1\n(b)",
      "a\nabstract class X {}\n",
      "class A { a = 1\n private ['b'] = 2 }",
      "class A { a = 1\n public *b() {} }",
      "class A { a: T\n ['b'] = 1 }",
      "class A { a\n declare x: 1\n ['b'] = 1 }",
      "class A { get: T\n x() {} }",
      "class A { static: T\n x = 1 }",
      "class A { a = 1;\n [k: string]: any\n ['b'] = 2 }",
      "if (a) b as T\nelse c",
      "do a as T\nwhile (b)",
    ] {
      assert_eq!(check(source), Ok(true), "{source}");
    }
  }

  #[test]
  fn leaves_what_has_a_runtime_meaning_to_the_transform() {
    for source in [
      "enum E { A }",
      "const enum E { A }",
      "namespace N { export const a = 1 }",
      "class A { constructor(private a: string) {} }",
      "class A { constructor(readonly a: string) {} }",
      "import a = require('a');",
      "export = a;",
      "@d class A {}",
      "class A { @d m() {} }",
      "class A { accessor a = 1 }",
      "const a = () => <T>{ a: 1 };",
      "const f = (a): {\n  x: 1\n} => a;",
      "const f = async <\n  T\n>(a: T) => a;",
      "new A<T>;",
      "import { T } from 't'; let a: T;",
      "import { T } from 't'; let a: T; function f(T) { return T }",
      "import x from 'x';",
      "import {} from 'x';",
      "interface I {} export { I };",
      "interface I {} export default I;",
      "import { a } from 'a'; export { a };",
    ] {
      assert_eq!(strip(source), None, "{source}");
    }
  }

  /// Whole projects under the same comparison: `FERRIJS_STRIP_CORPUS` names
  /// a file listing one TypeScript path a line.
  #[test]
  fn matches_the_transform_over_a_corpus() {
    let Some(list) = std::env::var_os("FERRIJS_STRIP_CORPUS") else {
      return;
    };
    let (mut stripped, mut transformed, mut failures) = (0, 0, Vec::new());
    for path in std::fs::read_to_string(list).expect("corpus list").lines() {
      let source = std::fs::read_to_string(path).expect("corpus file");
      match check(&source) {
        Ok(true) => stripped += 1,
        Ok(false) => transformed += 1,
        Err(error) => failures.push(format!("{path}: {}", error.chars().take(400).collect::<String>())),
      }
    }
    println!("{stripped} stripped, {transformed} left to the transform");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
  }
}

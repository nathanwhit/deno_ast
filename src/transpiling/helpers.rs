// Copyright 2018-2024 the Deno authors. All rights reserved. MIT license.

//! Inlines the runtime helpers oxc's transformer references.
//!
//! oxc can only import helpers from a runtime package (its `Inline` helper
//! mode is unimplemented), but transpiled Deno code can't depend on one. The
//! transformer is configured to import helpers from [`HELPER_MODULE`] and
//! [`inline_helpers`] then replaces each of those imports with a function
//! declaration of the same name, like swc did. Helpers those call are
//! declared after them under fresh names.

use std::collections::HashMap;
use std::collections::HashSet;

use oxc::allocator::Allocator;
use oxc::ast::ast::Argument;
use oxc::ast::ast::BindingIdentifier;
use oxc::ast::ast::BindingPattern;
use oxc::ast::ast::Expression;
use oxc::ast::ast::FunctionType;
use oxc::ast::ast::IdentifierReference;
use oxc::ast::ast::ImportDeclarationSpecifier;
use oxc::ast::ast::Program;
use oxc::ast::ast::Statement;
use oxc::ast_visit::Visit;
use oxc::ast_visit::VisitMut;
use oxc::parser::Source;
use oxc::span::SPAN;
use oxc::span::SourceType;
use oxc::span::Span;
use oxc::syntax::scope::ScopeFlags;

/// Module the transformer is told to import helpers from. It is never
/// emitted: every import of it is replaced by an inlined helper.
pub(super) const HELPER_MODULE: &str = "deno_ast:internal-helpers";

/// A runtime helper's inline implementation.
struct Helper {
  /// oxc's name for the helper.
  name: &'static str,
  /// Other helpers this one calls.
  deps: &'static [&'static str],
  /// A function declaration. `__name__` is replaced with the helper's local
  /// name, and `__<dep>__` with the local name of each dependency.
  source: &'static str,
}

/// tslib's `__decorate`, `__metadata` and `__param` are what the legacy
/// decorators transform calls. The others are from `@oxc-project/runtime`,
/// which the standard decorators transform calls, also through the class
/// properties transform it lowers decorated classes with. The decorator
/// helpers are adapted from esbuild's runtime (MIT licensed, Copyright (c)
/// 2020 Evan Wallace), with the module-level declarations of
/// `decorateElement` moved inside it. The others are Babel's, without the
/// fallbacks for runtimes lacking `Reflect` or `Symbol`.
const HELPERS: &[Helper] = &[
  Helper {
    name: "decorate",
    deps: &[],
    source: r#"function __name__(decorators, target, key, desc) {
  var c = arguments.length, r = c < 3 ? target : desc === null ? desc = Object.getOwnPropertyDescriptor(target, key) : desc, d;
  if (typeof Reflect === "object" && typeof Reflect.decorate === "function") r = Reflect.decorate(decorators, target, key, desc);
  else for (var i = decorators.length - 1; i >= 0; i--) if (d = decorators[i]) r = (c < 3 ? d(r) : c > 3 ? d(target, key, r) : d(target, key)) || r;
  return c > 3 && r && Object.defineProperty(target, key, r), r;
}"#,
  },
  Helper {
    name: "decorateMetadata",
    deps: &[],
    source: r#"function __name__(k, v) {
  if (typeof Reflect === "object" && typeof Reflect.metadata === "function") return Reflect.metadata(k, v);
}"#,
  },
  Helper {
    name: "decorateParam",
    deps: &[],
    source: r#"function __name__(paramIndex, decorator) {
  return function(target, key) {
    decorator(target, key, paramIndex);
  };
}"#,
  },
  Helper {
    name: "setClassName",
    deps: &[],
    source: r#"function __name__(target, name) {
  var desc = Object.getOwnPropertyDescriptor(target, "name");
  if (!desc || ("value" in desc && !desc.writable)) {
    name = typeof name === "symbol" ? name.description === void 0 ? "" : "[" + name.description + "]" : String(name);
    Object.defineProperty(target, "name", { value: name, configurable: true });
  }
  return target;
}"#,
  },
  Helper {
    name: "setFunctionName",
    deps: &[],
    source: r#"function __name__(fn, name, prefix) {
  if (typeof name === "symbol") name = name.description === void 0 ? "" : "[" + name.description + "]";
  try {
    Object.defineProperty(fn, "name", { configurable: true, value: prefix ? prefix + " " + name : name });
  } catch (e) {}
  return fn;
}"#,
  },
  Helper {
    name: "toSetter",
    deps: &[],
    source: r#"function __name__(fn, args, self) {
  args || (args = []);
  var index = args.length++;
  return Object.defineProperty({}, "_", {
    set: function set(value) {
      args[index] = value, fn.apply(self, args);
    }
  });
}"#,
  },
  Helper {
    name: "readOnlyError",
    deps: &[],
    source: r#"function __name__(name) {
  throw new TypeError('"' + name + '" is read-only');
}"#,
  },
  Helper {
    name: "writeOnlyError",
    deps: &[],
    source: r#"function __name__(name) {
  throw new TypeError('"' + name + '" is write-only');
}"#,
  },
  Helper {
    name: "toPropertyKey",
    deps: &[],
    source: r#"function __name__(arg) {
  var key = arg;
  if (typeof arg === "object" && arg !== null) {
    var toPrimitive = arg[Symbol.toPrimitive];
    if (toPrimitive !== void 0) {
      key = toPrimitive.call(arg, "string");
      if (typeof key === "object") throw new TypeError("@@toPrimitive must return a primitive value.");
    } else key = String(arg);
  }
  return typeof key === "symbol" ? key : key + "";
}"#,
  },
  Helper {
    name: "defineProperty",
    deps: &["toPropertyKey"],
    source: r#"function __name__(obj, key, value) {
  key = __toPropertyKey__(key);
  if (key in obj) Object.defineProperty(obj, key, { value: value, enumerable: true, configurable: true, writable: true });
  else obj[key] = value;
  return obj;
}"#,
  },
  Helper {
    name: "assertClassBrand",
    deps: &[],
    source: r#"function __name__(brand, receiver, value) {
  if (typeof brand === "function" ? brand === receiver : brand.has(receiver)) return arguments.length < 3 ? receiver : value;
  throw new TypeError("Private element is not present on this object");
}"#,
  },
  Helper {
    name: "checkPrivateRedeclaration",
    deps: &[],
    source: r#"function __name__(obj, privateCollection) {
  if (privateCollection.has(obj)) throw new TypeError("Cannot initialize the same private elements twice on an object");
}"#,
  },
  Helper {
    name: "classPrivateFieldInitSpec",
    deps: &["checkPrivateRedeclaration"],
    source: r#"function __name__(obj, privateMap, value) {
  __checkPrivateRedeclaration__(obj, privateMap);
  privateMap.set(obj, value);
}"#,
  },
  Helper {
    name: "classPrivateMethodInitSpec",
    deps: &["checkPrivateRedeclaration"],
    source: r#"function __name__(obj, privateSet) {
  __checkPrivateRedeclaration__(obj, privateSet);
  privateSet.add(obj);
}"#,
  },
  Helper {
    name: "classPrivateFieldGet2",
    deps: &["assertClassBrand"],
    source: r#"function __name__(privateMap, receiver) {
  return privateMap.get(__assertClassBrand__(privateMap, receiver));
}"#,
  },
  Helper {
    name: "classPrivateFieldSet2",
    deps: &["assertClassBrand"],
    source: r#"function __name__(privateMap, receiver, value) {
  privateMap.set(__assertClassBrand__(privateMap, receiver), value);
  return value;
}"#,
  },
  Helper {
    name: "checkInRHS",
    deps: &[],
    source: r#"function __name__(value) {
  if (Object(value) !== value) throw TypeError("right-hand side of 'in' should be an object, got " + (value !== null ? typeof value : "null"));
  return value;
}"#,
  },
  Helper {
    name: "superPropGet",
    deps: &[],
    source: r#"function __name__(classArg, property, receiver, flags) {
  var result = Reflect.get(Object.getPrototypeOf(flags & 1 ? classArg.prototype : classArg), property, receiver);
  return flags & 2 && typeof result === "function" ? function (args) {
    return result.apply(receiver, args);
  } : result;
}"#,
  },
  Helper {
    name: "superPropSet",
    deps: &[],
    source: r#"function __name__(classArg, property, value, receiver, isStrict, prototype) {
  var target = Object.getPrototypeOf(prototype ? classArg.prototype : classArg);
  if (!Reflect.set(target, property, value, receiver || target) && isStrict) throw new TypeError("failed to set property");
  return value;
}"#,
  },
  Helper {
    name: "decoratorKey",
    deps: &[],
    source: r#"function __name__() {
  return Symbol();
}"#,
  },
  Helper {
    name: "decoratorMetadata",
    deps: &[],
    source: r#"function __name__(array, target) {
  var symbolMetadata = Symbol.metadata || Symbol["for"]("Symbol.metadata");
  Object.defineProperty(target, symbolMetadata, { enumerable: true, configurable: true, writable: true, value: array[3] });
  return target;
}"#,
  },
  Helper {
    name: "runInitializers",
    deps: &[],
    source: r#"function __name__(array, flags, self, value) {
  for (var i = 0, fns = array[flags >> 1], n = fns && fns.length; i < n; i++) {
    flags & 1 ? fns[i].call(self) : (value = fns[i].call(self, value));
  }
  return value;
}"#,
  },
  Helper {
    name: "decoratorStart",
    deps: &["setClassName"],
    source: r#"function __name__(base, target, elements) {
  var symbolMetadata = Symbol.metadata || Symbol["for"]("Symbol.metadata");
  var parentMetadata = base == null ? null : base[symbolMetadata];
  var array = [, , , Object.create(parentMetadata == null ? null : parentMetadata)];
  if (elements) {
    array.p = elements.map(function (element) {
      var flags = element[0], name = element[1], key = element[2];
      var object = flags & 8 ? target : target.prototype;
      var desc = Object.getOwnPropertyDescriptor(object, key);
      delete object[key];
      if (desc.value) __setClassName__(desc.value, name);
      if (desc.get) {
        __setClassName__(desc.get, name);
        __setClassName__(desc.get, "get " + desc.get.name);
      }
      if (desc.set) {
        __setClassName__(desc.set, name);
        __setClassName__(desc.set, "set " + desc.set.name);
      }
      if ((flags & 7) === 2) delete desc.set;
      if ((flags & 7) === 3) delete desc.get;
      return desc;
    });
    for (var i = 0; i < elements.length; i++) {
      var element = elements[i], first = true;
      for (var j = 0; j < i && first; j++) first = (elements[j][0] & 8) !== (element[0] & 8) || elements[j][1] !== element[1];
      if (first || (element[0] & 7) === 4) Object.defineProperty(element[0] & 8 ? target : target.prototype, element[1], array.p[i]);
    }
  }
  return array;
}"#,
  },
  Helper {
    name: "decorateElement",
    deps: &["decoratorMetadata", "setClassName"],
    source: r#"function __name__(array, flags, name, decorators, target, elementInfo) {
  var decoratorStrings = ["class", "method", "getter", "setter", "accessor", "field", "value", "get", "set"];
  function expectFn(fn, message) {
    if (fn !== void 0 && typeof fn !== "function") throw new TypeError(message);
    return fn;
  }
  function decoratorContext(kind, name, done, metadata, fns) {
    return {
      kind: decoratorStrings[kind],
      name: name,
      metadata: metadata,
      addInitializer: function (fn) {
        if (done._) throw new TypeError("attempted to call addInitializer after decoration was finished");
        fns.push(expectFn(fn || null, "An initializer must be a function"));
      }
    };
  }
  function expectObject(x) {
    if (Object(x) !== x) throw new TypeError("Decorator access receiver must be an object");
  }
  function privateHas(brand, x) {
    expectObject(x);
    return typeof brand === "function" ? x === brand : brand.has(x);
  }
  function privateAccess(kind, brand, desc) {
    function check(x) {
      if (!privateHas(brand, x)) throw new TypeError("Private element is not present on this object");
    }
    var access = { has: function (x) { return privateHas(brand, x); } };
    if (kind !== 3) access.get = function (x) {
      check(x);
      return kind === 5 ? brand.get(x) : kind === 1 ? desc.value : desc.get.call(x);
    };
    if (kind > 2) access.set = function (x, value) {
      check(x);
      if (kind === 5) brand.set(x, value);
      else desc.set.call(x, value);
    };
    return access;
  }
  var k = flags & 7, s = !!(flags & 8), p = !!(flags & 16);
  if (k && !s && !p) target = target.prototype;
  if (!p && elementInfo && decorators.length === 0) {
    Object.defineProperty(target, name, elementInfo);
    return target;
  }
  var j = k > 3 ? array.length + 1 : k ? (s ? 1 : 2) : 0, key = decoratorStrings[k + 5];
  var initializers = k > 3 && (array[j - 1] = []), extraInitializers = array[j] || (array[j] = []);
  var desc = p ? elementInfo[1] : elementInfo || (k && k < 5 && Object.getOwnPropertyDescriptor(target, name));
  if (p && k < 5) {
    if (desc.value) Object.defineProperty(desc.value, "name", { value: name, configurable: true });
    if (desc.get) Object.defineProperty(desc.get, "name", { value: "get " + name, configurable: true });
    if (desc.set) Object.defineProperty(desc.set, "name", { value: "set " + name, configurable: true });
  }
  if (!k) {
    name = typeof name === "symbol" ? name.description === void 0 ? "" : "[" + name.description + "]" : String(name);
    __setClassName__(target, name);
  }
  for (var i = decorators.length - 1; i >= 0; i--) {
    var done = {}, ctx = decoratorContext(k, name, done, array[3], extraInitializers), it, fn;
    if (k) {
      ctx["static"] = s;
      ctx["private"] = p;
      if (p) ctx.access = privateAccess(k, elementInfo[0], desc);
      else {
        var access = (ctx.access = { has: function (x) { return name in x; } });
        if (k !== 3) access.get = function (x) {
          expectObject(x);
          return x[name];
        };
        if (k > 2) access.set = function (x, y) {
          expectObject(x);
          x[name] = y;
        };
      }
    }
    if (typeof decorators[i][1] !== "function") throw new TypeError("A decorator must be a function");
    it = Function.prototype.call.call(decorators[i][1], decorators[i][0], k ? (k < 4 ? desc[key] : k > 4 ? void 0 : { get: desc.get, set: desc.set }) : target, ctx);
    done._ = 1;
    if (k !== 4 || it === void 0) {
      if (expectFn(it, (k === 0 ? "class" : k === 5 ? "field" : "method") + " decorators must return a function or undefined")) k > 4 ? initializers.unshift(it) : k ? (desc[key] = it) : (target = it);
    } else if (typeof it !== "object" || it === null) {
      throw new TypeError("accessor decorators must return an object with get, set, or init properties or undefined");
    } else {
      if (expectFn((fn = it.get), "accessor.get must be a function")) desc.get = fn;
      if (expectFn((fn = it.set), "accessor.set must be a function")) desc.set = fn;
      if (expectFn((fn = it.init), "accessor.init must be a function")) initializers.unshift(fn);
    }
  }
  if (!k) __decoratorMetadata__(array, target);
  if (p) return k === 4 ? desc : k < 4 ? desc[key] : void 0;
  if (desc) Object.defineProperty(target, name, desc);
  return target;
}"#,
  },
];

fn find_helper(name: &str) -> Option<&'static Helper> {
  HELPERS.iter().find(|helper| helper.name == name)
}

/// Replaces the top-level imports (or `require`s, in scripts) of
/// [`HELPER_MODULE`] the transformer inserted with inlined helper functions.
/// Helpers that the imported ones depend on are declared after them.
///
/// Errors when a helper has no inline implementation.
pub(super) fn inline_helpers<'a>(
  allocator: &'a Allocator,
  program: &mut Program<'a>,
) -> Result<(), String> {
  // (statement index, local name, helper)
  let mut imports = Vec::new();
  for (index, stmt) in program.body.iter().enumerate() {
    if let Some((local, name)) = helper_import(stmt) {
      let Some(helper) = find_helper(name) else {
        return Err(format!(
          "Transpiling this code needs the runtime helper `{name}`, which deno_ast cannot inline."
        ));
      };
      imports.push((index, local.to_string(), helper));
    }
  }
  let Some(&(last_index, ..)) = imports.last() else {
    return Ok(());
  };

  // local names of every helper that will be declared
  let mut locals: HashMap<&'static str, String> = imports
    .iter()
    .map(|(_, local, helper)| (helper.name, local.clone()))
    .collect();
  let mut dependencies = Vec::new();
  let mut pending = imports
    .iter()
    .flat_map(|(_, _, helper)| helper.deps)
    .copied()
    .collect::<Vec<_>>();
  let mut used_names = None;
  while let Some(name) = pending.pop() {
    if locals.contains_key(name) {
      continue;
    }
    let helper = find_helper(name).expect("helper dependency is defined");
    let used_names = used_names.get_or_insert_with(|| {
      let mut collector = CollectNames::default();
      collector.visit_program(program);
      collector.0
    });
    let local = (1..)
      .map(|i| match i {
        1 => format!("_{name}"),
        i => format!("_{name}{i}"),
      })
      .find(|local| !used_names.contains(local.as_str()))
      .unwrap();
    locals.insert(name, local);
    dependencies.push(helper);
    pending.extend(helper.deps);
  }

  let next_node_id = program.next_node_id;
  let parse_helper = |helper: &Helper| {
    let mut source = helper.source.replace("__name__", &locals[helper.name]);
    for dep in helper.deps {
      source = source.replace(&format!("__{dep}__"), &locals[dep]);
    }
    // Parsed as an expression to take node ids from the program's counter,
    // as codegen finds the comments to print by node id.
    let expr = Source::from_str(&source, SourceType::mjs(), allocator)
      .parse_expression_with_node_ids(next_node_id);
    debug_assert!(expr.is_ok(), "{:?}", expr.as_ref().err());
    let Ok(Expression::FunctionExpression(mut function)) = expr else {
      unreachable!("helper source is a function");
    };
    function.r#type = FunctionType::FunctionDeclaration;
    function.pife = false;
    // The helper's spans point into its own source, not the file's.
    ResetSpans.visit_function(&mut function, ScopeFlags::Function);
    Statement::FunctionDeclaration(function)
  };

  for (index, _, helper) in &imports {
    program.body[*index] = parse_helper(helper);
  }
  for (offset, helper) in dependencies.into_iter().enumerate() {
    let stmt = parse_helper(helper);
    program.body.insert(last_index + 1 + offset, stmt);
  }
  Ok(())
}

/// Collects the names of every identifier in a program.
#[derive(Default)]
struct CollectNames<'a>(HashSet<&'a str>);

impl<'a> Visit<'a> for CollectNames<'a> {
  fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
    self.0.insert(it.name.as_str());
  }

  fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
    self.0.insert(it.name.as_str());
  }
}

/// If the statement imports a helper from [`HELPER_MODULE`], returns its local
/// name and the helper's name.
fn helper_import<'b>(stmt: &'b Statement<'_>) -> Option<(&'b str, &'b str)> {
  match stmt {
    // import _decorate from "<HELPER_MODULE>/helpers/decorate";
    Statement::ImportDeclaration(import) => {
      let helper = helper_name(import.source.value.as_str()?)?;
      let [ImportDeclarationSpecifier::ImportDefaultSpecifier(specifier)] =
        import.specifiers.as_ref()?.as_slice()
      else {
        return None;
      };
      Some((specifier.local.name.as_str(), helper))
    }
    // var _decorate = require("<HELPER_MODULE>/helpers/decorate");
    Statement::VariableDeclaration(decl) => {
      let [declarator] = decl.declarations.as_slice() else {
        return None;
      };
      let BindingPattern::BindingIdentifier(local) = &declarator.id else {
        return None;
      };
      let Some(Expression::CallExpression(call)) = &declarator.init else {
        return None;
      };
      if !call.callee.is_specific_id("require") {
        return None;
      }
      let [Argument::StringLiteral(source)] = call.arguments.as_slice() else {
        return None;
      };
      let helper = helper_name(source.value.as_str()?)?;
      Some((local.name.as_str(), helper))
    }
    _ => None,
  }
}

fn helper_name(specifier: &str) -> Option<&str> {
  specifier
    .strip_prefix(HELPER_MODULE)?
    .strip_prefix("/helpers/")
}

struct ResetSpans;

impl<'a> VisitMut<'a> for ResetSpans {
  fn visit_span(&mut self, span: &mut Span) {
    *span = SPAN;
  }
}

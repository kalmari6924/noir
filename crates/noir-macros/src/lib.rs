//! Zero-dependency procedural macros for `noir`:
//! - `#[derive(WireStruct)]`: generates fixed-size native-endian wire encoding/decoding.
//! - `#[derive(CycleEnum)]`: generates `ALL`, `index`, `next`, and `prev` on unit enums.
//! - `define_fsm!`: compiles declarative sans-IO state machines into zero-allocation Rust enums.

use proc_macro::{Delimiter, Group, TokenStream, TokenTree};
use std::collections::BTreeSet;
use std::fmt::Write;

// =============================================================================
// #[derive(WireStruct)]
// =============================================================================

#[proc_macro_derive(WireStruct)]
pub fn derive_wire_struct(input: TokenStream) -> TokenStream {
    let tokens: Vec<TokenTree> = input.into_iter().collect();
    let Some(struct_pos) = tokens.iter().position(|t| is_ident(t, "struct")) else {
        panic!("WireStruct can only be derived on structs");
    };
    let struct_name = match tokens.get(struct_pos + 1) {
        Some(TokenTree::Ident(id)) => id.to_string(),
        _ => panic!("WireStruct: expected struct name"),
    };
    let Some(TokenTree::Group(body)) = tokens
        .iter()
        .skip(struct_pos + 2)
        .find(|t| matches!(t, TokenTree::Group(g) if g.delimiter() == Delimiter::Brace))
    else {
        panic!("WireStruct: expected braced struct body");
    };

    let mut fields: Vec<(String, String, usize)> = Vec::new();
    let body_tokens: Vec<TokenTree> = body.stream().into_iter().collect();
    let mut i = 0;
    while i < body_tokens.len() {
        // Skip attributes (#[...]) and visibility (pub, pub(crate))
        if is_punct(&body_tokens[i], '#') {
            i += 2;
            continue;
        }
        if is_ident(&body_tokens[i], "pub") {
            i += 1;
            if matches!(body_tokens.get(i), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis)
            {
                i += 1;
            }
            continue;
        }
        let field_name = match body_tokens.get(i) {
            Some(TokenTree::Ident(id)) => id.to_string(),
            _ => {
                i += 1;
                continue;
            }
        };
        if !matches!(body_tokens.get(i + 1), Some(p) if is_punct(p, ':')) {
            i += 1;
            continue;
        }
        let field_type = match body_tokens.get(i + 2) {
            Some(TokenTree::Ident(id)) => id.to_string(),
            other => panic!("WireStruct: unsupported field type for `{field_name}`: {other:?}"),
        };
        let size = match field_type.as_str() {
            "u8" | "i8" => 1,
            "u16" | "i16" => 2,
            "u32" | "i32" | "f32" => 4,
            "u64" | "i64" | "f64" => 8,
            other => {
                panic!("WireStruct: field `{field_name}` has unsupported primitive type `{other}`")
            }
        };
        fields.push((field_name, field_type, size));
        i += 3;
        while i < body_tokens.len() && !is_punct(&body_tokens[i], ',') {
            i += 1;
        }
        if i < body_tokens.len() {
            i += 1;
        }
    }

    let total_size: usize = fields.iter().map(|(_, _, sz)| *sz).sum();
    let mut code = String::new();
    let _ = writeln!(code, "impl {struct_name} {{");
    let _ = writeln!(code, "    pub const WIRE_SIZE: usize = {total_size};");
    let _ = writeln!(
        code,
        "    pub fn to_wire_bytes(&self) -> [u8; Self::WIRE_SIZE] {{"
    );
    let _ = writeln!(code, "        let mut out = [0u8; Self::WIRE_SIZE];");
    let mut offset = 0usize;
    for (name, _ty, sz) in &fields {
        let end = offset + sz;
        let _ = writeln!(
            code,
            "        out[{offset}..{end}].copy_from_slice(&self.{name}.to_ne_bytes());"
        );
        offset = end;
    }
    let _ = writeln!(code, "        out");
    let _ = writeln!(code, "    }}");
    let _ = writeln!(
        code,
        "    pub fn from_wire_bytes(bytes: &[u8]) -> Option<Self> {{"
    );
    let _ = writeln!(
        code,
        "        if bytes.len() < Self::WIRE_SIZE {{ return None; }}"
    );
    let _ = writeln!(code, "        Some(Self {{");
    offset = 0;
    for (name, ty, sz) in &fields {
        let end = offset + sz;
        let _ = writeln!(
            code,
            "            {name}: {ty}::from_ne_bytes(bytes[{offset}..{end}].try_into().ok()?),"
        );
        offset = end;
    }
    let _ = writeln!(code, "        }})");
    let _ = writeln!(code, "    }}");
    let _ = writeln!(code, "}}");

    code.parse().expect("WireStruct generated invalid tokens")
}

// =============================================================================
// #[derive(CycleEnum)]
// =============================================================================

#[proc_macro_derive(CycleEnum)]
pub fn derive_cycle_enum(input: TokenStream) -> TokenStream {
    let tokens: Vec<TokenTree> = input.into_iter().collect();
    let Some(enum_pos) = tokens.iter().position(|t| is_ident(t, "enum")) else {
        panic!("CycleEnum can only be derived on enums");
    };
    let enum_name = match tokens.get(enum_pos + 1) {
        Some(TokenTree::Ident(id)) => id.to_string(),
        _ => panic!("CycleEnum: expected enum name"),
    };
    let Some(TokenTree::Group(body)) = tokens
        .iter()
        .skip(enum_pos + 2)
        .find(|t| matches!(t, TokenTree::Group(g) if g.delimiter() == Delimiter::Brace))
    else {
        panic!("CycleEnum: expected braced enum body");
    };

    let mut variants = Vec::new();
    let body_tokens: Vec<TokenTree> = body.stream().into_iter().collect();
    let mut i = 0;
    while i < body_tokens.len() {
        if is_punct(&body_tokens[i], '#') {
            i += 2;
            continue;
        }
        if let TokenTree::Ident(id) = &body_tokens[i] {
            variants.push(id.to_string());
        }
        i += 1;
        while i < body_tokens.len() && !is_punct(&body_tokens[i], ',') {
            i += 1;
        }
        if i < body_tokens.len() {
            i += 1;
        }
    }

    assert!(
        !variants.is_empty(),
        "CycleEnum requires at least one variant"
    );

    let all_list = variants
        .iter()
        .map(|v| format!("Self::{v}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut index_arms = String::new();
    for (idx, v) in variants.iter().enumerate() {
        let _ = writeln!(index_arms, "            Self::{v} => {idx},");
    }

    let code = format!(
        "impl {enum_name} {{\n\
             pub const ALL: &'static [Self] = &[{all_list}];\n\
             pub const fn index(self) -> usize {{\n\
                 match self {{\n{index_arms}        }}\n\
             }}\n\
             pub const fn next(self) -> Self {{\n\
                 Self::ALL[(self.index() + 1) % Self::ALL.len()]\n\
             }}\n\
             pub const fn prev(self) -> Self {{\n\
                 Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]\n\
             }}\n\
         }}"
    );
    code.parse().expect("CycleEnum generated invalid tokens")
}

// =============================================================================
// define_fsm! { machine Name { initial S; states [S1, S2]; ... } }
// =============================================================================

struct FsmTransition {
    event: String,
    sources: Option<Vec<String>>,
    target: String,
    guard: Option<String>,
    effects: Vec<String>,
}

struct FsmDefer {
    event: String,
    states: Vec<String>,
}

struct FsmDef {
    name: String,
    initial: String,
    states: BTreeSet<String>,
    events: BTreeSet<String>,
    effects: BTreeSet<String>,
    guards: BTreeSet<String>,
    defers: Vec<FsmDefer>,
    transitions: Vec<FsmTransition>,
}

#[proc_macro]
pub fn define_fsm(input: TokenStream) -> TokenStream {
    let tokens: Vec<TokenTree> = input.into_iter().collect();
    let mut out = String::new();
    let mut i = 0;

    while i < tokens.len() {
        if !is_ident(&tokens[i], "machine") {
            panic!("define_fsm!: expected `machine`, found {:?}", tokens[i]);
        }
        let name = match tokens.get(i + 1) {
            Some(TokenTree::Ident(id)) => id.to_string(),
            _ => panic!("define_fsm!: expected machine name"),
        };
        let Some(TokenTree::Group(body)) = tokens.get(i + 2) else {
            panic!("define_fsm!: expected braced block for machine `{name}`");
        };
        if body.delimiter() != Delimiter::Brace {
            panic!("define_fsm!: expected `{{ ... }}` for machine `{name}`");
        }
        let fsm = parse_machine(&name, body);
        emit_machine(&mut out, &fsm);
        i += 3;
    }

    out.parse().expect("define_fsm! generated invalid tokens")
}

fn parse_machine(name: &str, body: &Group) -> FsmDef {
    let toks: Vec<TokenTree> = body.stream().into_iter().collect();
    let mut fsm = FsmDef {
        name: name.to_string(),
        initial: String::new(),
        states: BTreeSet::new(),
        events: BTreeSet::new(),
        effects: BTreeSet::new(),
        guards: BTreeSet::new(),
        defers: Vec::new(),
        transitions: Vec::new(),
    };

    let mut i = 0;
    while i < toks.len() {
        if is_ident(&toks[i], "initial") {
            fsm.initial = expect_ident(&toks, i + 1, "initial state");
            i += 2;
            skip_semi(&toks, &mut i);
        } else if is_ident(&toks[i], "states") {
            let group = expect_group(&toks, i + 1, Delimiter::Bracket, "states [...]");
            for s in parse_ident_list(group) {
                fsm.states.insert(s);
            }
            i += 2;
            skip_semi(&toks, &mut i);
        } else if is_ident(&toks[i], "defer") {
            let event = expect_ident(&toks, i + 1, "defer event");
            fsm.events.insert(event.clone());
            if !toks.get(i + 2).is_some_and(|t| is_ident(t, "in")) {
                panic!("define_fsm!: expected `in` after defer event `{event}`");
            }
            let group = expect_group(&toks, i + 3, Delimiter::Bracket, "defer states [...]");
            let states = parse_ident_list(group);
            fsm.defers.push(FsmDefer { event, states });
            i += 4;
            skip_semi(&toks, &mut i);
        } else if is_ident(&toks[i], "on") {
            let event = expect_ident(&toks, i + 1, "event name");
            fsm.events.insert(event.clone());
            if !toks.get(i + 2).is_some_and(|t| is_ident(t, "from")) {
                panic!("define_fsm!: expected `from` after event `{event}`");
            }
            i += 3;
            let sources = if toks.get(i).is_some_and(|t| is_ident(t, "_")) {
                i += 1;
                None
            } else if let Some(TokenTree::Group(g)) = toks.get(i) {
                if g.delimiter() != Delimiter::Bracket {
                    panic!("define_fsm!: expected `_`, state ident, or `[S1, S2]`");
                }
                i += 1;
                Some(parse_ident_list(g))
            } else {
                let s = expect_ident(&toks, i, "source state");
                i += 1;
                Some(vec![s])
            };
            // Expect `=>`
            if !(toks.get(i).is_some_and(|t| is_punct(t, '='))
                && toks.get(i + 1).is_some_and(|t| is_punct(t, '>')))
            {
                panic!("define_fsm!: expected `=>` in transition for `{event}`");
            }
            i += 2;
            let target = expect_ident(&toks, i, "target state");
            i += 1;

            let mut guard = None;
            if toks.get(i).is_some_and(|t| is_ident(t, "when")) {
                let g = expect_ident(&toks, i + 1, "guard function");
                fsm.guards.insert(g.clone());
                guard = Some(g);
                i += 2;
            }

            let mut effects = Vec::new();
            if toks.get(i).is_some_and(|t| is_ident(t, "emit")) {
                let group = expect_group(&toks, i + 1, Delimiter::Bracket, "emit [...]");
                for e in parse_ident_list(group) {
                    fsm.effects.insert(e.clone());
                    effects.push(e);
                }
                i += 2;
            }

            skip_semi(&toks, &mut i);
            fsm.transitions.push(FsmTransition {
                event,
                sources,
                target,
                guard,
                effects,
            });
        } else {
            panic!("define_fsm!: unexpected token `{:?}` in `{name}`", toks[i]);
        }
    }

    assert!(
        fsm.states.contains(&fsm.initial),
        "define_fsm!: initial state `{}` not declared in `{name}`",
        fsm.initial
    );
    for tr in &fsm.transitions {
        assert!(
            fsm.states.contains(&tr.target),
            "define_fsm!: unknown target state `{}` in `{name}`",
            tr.target
        );
        if let Some(ref srcs) = tr.sources {
            for s in srcs {
                assert!(
                    fsm.states.contains(s),
                    "define_fsm!: unknown source state `{s}` in `{name}`"
                );
            }
        }
    }
    fsm
}

fn emit_machine(out: &mut String, fsm: &FsmDef) {
    let base = fsm.name.strip_suffix("Machine").unwrap_or(&fsm.name);
    let state_enum = format!("{base}State");
    let event_enum = format!("{base}Event");
    let effect_enum = format!("{base}Effect");
    let guards_trait = format!("{base}Guards");
    let error_ty = format!("{base}TransitionError");
    let has_guards = !fsm.guards.is_empty();

    let _ = writeln!(
        out,
        "#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]\npub enum {state_enum} {{"
    );
    for s in &fsm.states {
        let _ = writeln!(out, "    {s},");
    }
    let _ = writeln!(out, "}}");

    let _ = writeln!(
        out,
        "#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]\npub enum {event_enum} {{"
    );
    for e in &fsm.events {
        let _ = writeln!(out, "    {e},");
    }
    let _ = writeln!(out, "}}");

    let _ = writeln!(
        out,
        "#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]\npub enum {effect_enum} {{"
    );
    for ef in &fsm.effects {
        let _ = writeln!(out, "    {ef},");
    }
    let _ = writeln!(out, "}}");

    if has_guards {
        let _ = writeln!(out, "pub trait {guards_trait} {{");
        for g in &fsm.guards {
            let _ = writeln!(out, "    fn {g}(&self) -> bool;");
        }
        let _ = writeln!(out, "}}");
    }

    let _ = writeln!(
        out,
        "#[derive(Clone, Copy, Debug, Eq, PartialEq)]\npub struct {error_ty} {{\n    pub state: {state_enum},\n    pub event: {event_enum},\n}}"
    );
    let _ = writeln!(
        out,
        "#[derive(Clone, Copy, Debug, Eq, PartialEq)]\npub struct {} {{\n    state: {state_enum},\n}}",
        fsm.name
    );
    let _ = writeln!(
        out,
        "impl Default for {} {{ fn default() -> Self {{ Self::new() }} }}",
        fsm.name
    );
    let _ = writeln!(out, "impl {} {{", fsm.name);
    let _ = writeln!(
        out,
        "    pub const fn new() -> Self {{ Self {{ state: {state_enum}::{} }} }}",
        fsm.initial
    );
    let _ = writeln!(
        out,
        "    #[inline] pub const fn state(&self) -> {state_enum} {{ self.state }}"
    );
    let _ = writeln!(
        out,
        "    pub const fn is_deferred(&self, event: {event_enum}) -> bool {{"
    );
    if fsm.defers.is_empty() {
        let _ = writeln!(out, "        let _ = event; false");
    } else {
        let _ = writeln!(out, "        matches!((self.state, event),");
        for (idx, d) in fsm.defers.iter().enumerate() {
            let prefix = if idx == 0 { "" } else { " | " };
            let pats = d
                .states
                .iter()
                .map(|s| format!("{state_enum}::{s}"))
                .collect::<Vec<_>>()
                .join(" | ");
            let _ = writeln!(
                out,
                "            {prefix}({pats}, {event_enum}::{})",
                d.event
            );
        }
        let _ = writeln!(out, "        )");
    }
    let _ = writeln!(out, "    }}");

    if has_guards {
        let _ = writeln!(
            out,
            "    pub fn transition(&mut self, event: {event_enum}, guards: &impl {guards_trait}) -> Result<&'static [{effect_enum}], {error_ty}> {{"
        );
    } else {
        let _ = writeln!(
            out,
            "    pub fn transition(&mut self, event: {event_enum}) -> Result<&'static [{effect_enum}], {error_ty}> {{"
        );
    }

    let mut ordered: Vec<&FsmTransition> = fsm
        .transitions
        .iter()
        .filter(|t| t.sources.is_some())
        .collect();
    ordered.extend(fsm.transitions.iter().filter(|t| t.sources.is_none()));

    let _ = writeln!(out, "        match (self.state, event) {{");
    for tr in ordered {
        let src_pat = match &tr.sources {
            Some(srcs) => srcs
                .iter()
                .map(|s| format!("{state_enum}::{s}"))
                .collect::<Vec<_>>()
                .join(" | "),
            None => String::from("_"),
        };
        let guard_clause = match &tr.guard {
            Some(g) => format!(" if guards.{g}()"),
            None => String::new(),
        };
        let ef_list = tr
            .effects
            .iter()
            .map(|e| format!("{effect_enum}::{e}"))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(
            out,
            "            ({src_pat}, {event_enum}::{}){guard_clause} => {{ self.state = {state_enum}::{}; Ok(&[{ef_list}]) }}",
            tr.event, tr.target
        );
    }
    let _ = writeln!(
        out,
        "            (state, event) => Err({error_ty} {{ state, event }}),"
    );
    let _ = writeln!(out, "        }}\n    }}\n}}");
}

fn is_ident(tok: &TokenTree, name: &str) -> bool {
    matches!(tok, TokenTree::Ident(id) if id.to_string() == name)
}

fn is_punct(tok: &TokenTree, ch: char) -> bool {
    matches!(tok, TokenTree::Punct(p) if p.as_char() == ch)
}

fn expect_ident(toks: &[TokenTree], idx: usize, ctx: &str) -> String {
    match toks.get(idx) {
        Some(TokenTree::Ident(id)) => id.to_string(),
        other => panic!("define_fsm!: expected ident for {ctx}, found {other:?}"),
    }
}

fn expect_group<'a>(toks: &'a [TokenTree], idx: usize, delim: Delimiter, ctx: &str) -> &'a Group {
    match toks.get(idx) {
        Some(TokenTree::Group(g)) if g.delimiter() == delim => g,
        other => panic!("define_fsm!: expected {ctx}, found {other:?}"),
    }
}

fn parse_ident_list(group: &Group) -> Vec<String> {
    group
        .stream()
        .into_iter()
        .filter_map(|t| match t {
            TokenTree::Ident(id) => Some(id.to_string()),
            TokenTree::Punct(p) if p.as_char() == ',' => None,
            other => panic!("define_fsm!: unexpected token `{other:?}` in list"),
        })
        .collect()
}

fn skip_semi(toks: &[TokenTree], idx: &mut usize) {
    if toks.get(*idx).is_some_and(|t| is_punct(t, ';')) {
        *idx += 1;
    }
}

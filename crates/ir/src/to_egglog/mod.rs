//! AST to egglog IR lowering.
//!
//! Converts `edge_ast::Program` into `EvmProgram` by walking the AST
//! and producing IR nodes. This follows the pattern from eggcc's
//! `TreeToEgglog` but targets EVM-specific IR constructs.

mod calls;
mod composite;
mod control_flow;
mod dispatch;
mod expr;
mod function;
mod pattern;
mod storage;
mod types;

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use indexmap::IndexMap;

use crate::{
    ast_helpers,
    schema::{
        DataLocation, EvmBaseType, EvmContext, EvmContract, EvmExpr, EvmProgram, EvmType, RcExpr,
    },
    IrError,
};

/// Check if an expression references any variable from a set of names.
///
/// Used during lowering to ensure a `LetBind` init expression doesn't reference
/// variables whose `LetBinds` are inner (not yet allocated).
pub(crate) fn references_any_var(expr: &RcExpr, names: &HashSet<&str>) -> bool {
    let mut visited = HashSet::new();
    references_any_var_inner(expr, names, &mut visited)
}

fn references_any_var_inner(
    expr: &RcExpr,
    names: &HashSet<&str>,
    visited: &mut HashSet<usize>,
) -> bool {
    let ptr = Rc::as_ptr(expr) as usize;
    if !visited.insert(ptr) {
        return false;
    }
    match expr.as_ref() {
        EvmExpr::Var(n) => names.contains(n.as_str()),
        EvmExpr::Const(..)
        | EvmExpr::Arg(..)
        | EvmExpr::Empty(..)
        | EvmExpr::Selector(_)
        | EvmExpr::StorageField(..)
        | EvmExpr::Drop(_)
        | EvmExpr::LoopControl(..)
        | EvmExpr::LoopBoundary(..)
        | EvmExpr::MemRegion(..) => false,
        EvmExpr::InlineAsm(inputs, _, _) => inputs
            .iter()
            .any(|inp| references_any_var_inner(inp, names, visited)),
        EvmExpr::Bop(_, a, b) | EvmExpr::Concat(a, b) | EvmExpr::DoWhile(a, b) => {
            references_any_var_inner(a, names, visited)
                || references_any_var_inner(b, names, visited)
        }
        EvmExpr::Uop(_, a)
        | EvmExpr::Get(a, _)
        | EvmExpr::DynAlloc(a)
        | EvmExpr::AllocRegion(_, a, _) => references_any_var_inner(a, names, visited),
        EvmExpr::Top(_, a, b, c) | EvmExpr::Revert(a, b, c) | EvmExpr::ReturnOp(a, b, c) => {
            references_any_var_inner(a, names, visited)
                || references_any_var_inner(b, names, visited)
                || references_any_var_inner(c, names, visited)
        }
        EvmExpr::RegionStore(_, _, val, state) => {
            references_any_var_inner(val, names, visited)
                || references_any_var_inner(state, names, visited)
        }
        EvmExpr::RegionLoad(_, _, state) => references_any_var_inner(state, names, visited),
        EvmExpr::If(c, i, t, e) => {
            references_any_var_inner(c, names, visited)
                || references_any_var_inner(i, names, visited)
                || references_any_var_inner(t, names, visited)
                || references_any_var_inner(e, names, visited)
        }
        EvmExpr::VarStore(_, v) => references_any_var_inner(v, names, visited),
        EvmExpr::LetBind(_, init, body) => {
            references_any_var_inner(init, names, visited)
                || references_any_var_inner(body, names, visited)
        }
        EvmExpr::EnvRead(_, s) => references_any_var_inner(s, names, visited),
        EvmExpr::EnvRead1(_, a, s) => {
            references_any_var_inner(a, names, visited)
                || references_any_var_inner(s, names, visited)
        }
        EvmExpr::Log(_, topics, data_offset, data_size, state) => {
            topics
                .iter()
                .any(|t| references_any_var_inner(t, names, visited))
                || references_any_var_inner(data_offset, names, visited)
                || references_any_var_inner(data_size, names, visited)
                || references_any_var_inner(state, names, visited)
        }
        EvmExpr::ExtCall(a, b, c, d, e, f, g) => [a, b, c, d, e, f, g]
            .iter()
            .any(|x| references_any_var_inner(x, names, visited)),
        EvmExpr::Call(_, args) => args
            .iter()
            .any(|a| references_any_var_inner(a, names, visited)),
        EvmExpr::Function(_, _, _, body) => references_any_var_inner(body, names, visited),
    }
}

/// Tracks a variable binding during lowering.
#[derive(Debug, Clone)]
pub(crate) struct VarBinding {
    /// The current value expression (for storage/transient: the IR tree; for memory-backed: ignored)
    pub value: RcExpr,
    /// Where this variable lives
    pub location: DataLocation,
    /// For storage variables, the slot index
    pub storage_slot: Option<usize>,
    /// The type
    pub _ty: EvmType,
    /// For memory-backed local variables, the `LetBind` variable name
    pub let_bind_name: Option<String>,
    /// For struct/array-typed variables: the type name (for field/index lookup)
    pub composite_type: Option<String>,
    /// For struct/array-typed variables: the memory base offset
    pub composite_base: Option<RcExpr>,
    /// For generic composite types: the concrete type arguments (e.g., [addr, u256] for Map<addr, u256>)
    pub composite_type_args: Vec<edge_ast::ty::TypeSig>,
    /// Whether this variable is a dynamically-allocated memory pointer (&dm type)
    pub is_dynamic_memory: bool,
    /// Symbolic region ID for region-based field access (RegionStore/RegionLoad).
    /// Set when the struct instance has a known allocation site.
    pub region_id: Option<i64>,
}

/// Scope for variable resolution during lowering.
#[derive(Debug, Clone)]
pub(crate) struct Scope {
    /// Variable bindings: name -> binding
    pub bindings: IndexMap<String, VarBinding>,
}

#[derive(Debug)]
struct LoopScope {
    inline_depth: usize,
    has_continue: bool,
}

impl Scope {
    pub(crate) fn new() -> Self {
        Self {
            bindings: IndexMap::new(),
        }
    }
}

/// A contract function: (name, params, returns, body).
pub(crate) type ContractFunction = (
    String,
    Vec<(String, edge_ast::ty::TypeSig)>,
    Vec<edge_ast::ty::TypeSig>,
    edge_ast::CodeBlock,
);

/// A free/comptime function with metadata.
#[derive(Debug, Clone)]
pub(crate) struct FreeFnInfo {
    pub name: String,
    pub params: Vec<(String, edge_ast::ty::TypeSig)>,
    pub returns: Vec<edge_ast::ty::TypeSig>,
    pub body: edge_ast::CodeBlock,
    pub is_comptime: bool,
    pub type_params: Vec<edge_ast::ty::TypeParam>,
}

/// Info about a generic type template (struct/union with type params).
#[derive(Debug, Clone)]
pub(crate) struct GenericTypeTemplate {
    pub type_params: Vec<edge_ast::ty::TypeParam>,
    pub type_sig: edge_ast::ty::TypeSig,
}

/// Stored impl block for a generic type, used during monomorphization.
#[derive(Debug, Clone)]
pub(crate) struct GenericImplBlock {
    pub type_params: Vec<edge_ast::ty::TypeParam>,
    pub trait_impl: Option<String>, // trait name, or None for inherent impl
    /// The trait's type arguments (e.g., `[K, V]` for `impl Foo: Index<K, V>`)
    pub trait_type_params: Vec<edge_ast::ty::TypeParam>,
    pub items: Vec<edge_ast::item::ImplItem>,
}

/// Packed layout for a single field within a packed struct.
#[derive(Debug, Clone)]
pub(crate) struct PackedFieldLayout {
    /// Bit offset from LSB within the word
    pub bit_offset: u16,
    /// Bit width of this field
    pub bit_width: u16,
    /// Which 256-bit word this field lives in (0 for single-word packed structs)
    pub word_index: usize,
}

/// Layout information for a packed struct.
#[derive(Debug, Clone)]
pub(crate) struct PackedLayout {
    /// Total bits used across all fields
    pub _total_bits: u16,
    /// Number of 256-bit words needed
    pub word_count: usize,
    /// Per-field layout information (same order as fields vec)
    pub field_layouts: Vec<PackedFieldLayout>,
}

/// Extended struct type info that tracks packed-ness.
#[derive(Debug, Clone)]
pub(crate) struct StructTypeInfo {
    /// Field definitions: (name, type)
    pub fields: Vec<(String, EvmType)>,
    /// Whether this is a packed struct
    pub is_packed: bool,
    /// Layout info for packed structs
    pub packed_layout: Option<PackedLayout>,
}

impl StructTypeInfo {
    /// Create an unpacked struct type info.
    pub(crate) const fn unpacked(fields: Vec<(String, EvmType)>) -> Self {
        Self {
            fields,
            is_packed: false,
            packed_layout: None,
        }
    }

    /// Create a packed struct type info, computing layout from field types.
    pub(crate) fn packed(fields: Vec<(String, EvmType)>) -> Self {
        let mut field_layouts = Vec::with_capacity(fields.len());

        // Compute total bits first (for MSB-first layout)
        let total_bits: u16 = fields
            .iter()
            .map(|(_, ty)| match ty {
                EvmType::Base(b) => b.bit_width(),
                _ => 256,
            })
            .sum();

        // Fields are packed MSB-first: first field at highest bits, last at lowest.
        // We compute bit_offset from LSB for each field.
        let mut remaining_bits = total_bits;
        for (_, ty) in &fields {
            let width = match ty {
                EvmType::Base(b) => b.bit_width(),
                _ => 256,
            };
            remaining_bits -= width;
            field_layouts.push(PackedFieldLayout {
                bit_offset: remaining_bits,
                bit_width: width,
                word_index: 0, // TODO: multi-word support
            });
        }

        let word_count = (total_bits as usize).div_ceil(256);

        Self {
            fields,
            is_packed: true,
            packed_layout: Some(PackedLayout {
                _total_bits: total_bits,
                word_count: word_count.max(1),
                field_layouts,
            }),
        }
    }
}

/// Trait definition info.
#[derive(Debug, Clone)]
pub(crate) struct TraitInfo {
    pub supertraits: Vec<String>,
    /// Required methods (no default body)
    pub required_methods: Vec<(String, edge_ast::item::FnDecl)>,
    /// Default methods (have a body)
    pub default_methods: Vec<(String, edge_ast::item::FnDecl, edge_ast::CodeBlock)>,
}

/// Trait implementation info.
#[derive(Debug, Clone)]
pub(crate) struct TraitImplInfo {
    pub methods: IndexMap<String, (edge_ast::item::FnDecl, edge_ast::CodeBlock)>,
    /// Trait type arguments from the impl declaration (e.g., `[K, V]` for `impl Foo: Index<K, V>`).
    pub trait_type_args: Vec<edge_ast::ty::TypeSig>,
    pub span: edge_types::span::Span,
}

/// An inherent method (from impl block without trait).
#[derive(Debug, Clone)]
pub(crate) struct InherentMethod {
    pub fn_decl: edge_ast::item::FnDecl,
    pub body: edge_ast::CodeBlock,
}

/// Converts Edge AST to the egglog-based EVM IR.
#[derive(Debug)]
pub struct AstToEgglog {
    /// Scope stack (innermost last)
    pub(crate) scopes: Vec<Scope>,
    /// Current state expression (for threading side effects)
    pub(crate) current_state: RcExpr,
    /// Current context
    pub(crate) current_ctx: EvmContext,
    /// Persistent storage slot counter for the current contract
    pub(crate) next_storage_slot: usize,
    /// Transient storage slot counter for the current contract
    pub(crate) next_transient_slot: usize,
    /// Storage field IR nodes for the current contract
    pub(crate) storage_fields: Vec<RcExpr>,
    /// Internal functions available for inlining in the current contract
    /// Maps function name -> (`fn_decl` ref data, body)
    pub(crate) contract_functions: Vec<ContractFunction>,
    /// Free functions and comptime functions available for calling/inlining
    pub(crate) free_fn_bodies: Vec<FreeFnInfo>,
    /// Lowered Function IR nodes to attach to the contract runtime
    pub(crate) lowered_functions: Vec<RcExpr>,
    /// Events declared in the program (name -> (params with indexed info and type))
    pub(crate) events: IndexMap<String, Vec<(String, bool, edge_ast::ty::TypeSig)>>,
    /// Inline call depth — when > 0, `return` produces just the value (no RETURN opcode)
    pub(crate) inline_depth: usize,
    /// 当前循环作用域及其声明时的内联深度。
    loop_scopes: Vec<LoopScope>,
    /// Counter for generating unique variable names during inlining
    pub(crate) inline_counter: usize,
    /// Prefix for variable names when inlining (empty at top level)
    pub(crate) inline_prefix: String,
    /// Active type parameter substitutions (e.g., {"K": "addr", "V": "u256"} when inlining Map<addr, u256> methods)
    pub(crate) type_param_subst: HashMap<String, String>,
    /// Union/enum type declarations: `type_name` -> `[(variant_name, has_data)]`
    /// Variant index is its position in the vector.
    pub(crate) union_types: IndexMap<String, Vec<(String, bool)>>,
    /// Struct type declarations: `type_name` -> struct type info (fields, packed layout)
    /// Field index is its position in the fields vector.
    pub(crate) struct_types: IndexMap<String, StructTypeInfo>,
    /// Type aliases: name -> `TypeSig` (for resolving named types like `FiveInts`)
    pub(crate) type_aliases: IndexMap<String, edge_ast::ty::TypeSig>,
    /// Storage array fields: `field_name` -> `(base_slot, array_length)`
    pub(crate) storage_array_fields: IndexMap<String, (usize, usize)>,
    /// Next available region ID for symbolic memory allocation.
    pub(crate) next_region_id: i64,
    /// Mapping from region ID to the `LetBind` variable name that holds the base pointer.
    /// Used by the post-egglog resolution pass to convert RegionStore/RegionLoad to MStore/MLoad.
    pub(crate) region_var_map: IndexMap<i64, String>,
    /// Tracks the last composite allocation `(type_name, base_expr)` for wiring
    /// struct/array assignments to variable bindings.
    pub(crate) last_composite_alloc: Option<(String, RcExpr)>,
    /// Module prefixes from `use std::math`-style whole-module imports.
    /// When set, `math::mul_div_down` resolves to `mul_div_down`.
    pub(crate) module_prefixes: HashSet<String>,

    // ---- Generics & Traits ----
    /// Generic type templates: name -> template info (type params + original `TypeSig`)
    pub(crate) generic_type_templates: IndexMap<String, GenericTypeTemplate>,
    /// Generic impl blocks: `base_type_name` -> list of impl blocks (for monomorphization)
    pub(crate) generic_impl_blocks: IndexMap<String, Vec<GenericImplBlock>>,
    /// Cache of monomorphized types: (`generic_name`, `concrete_types`) -> `mangled_name`
    pub(crate) monomorphized_types: IndexMap<(String, Vec<String>), String>,
    /// Generic function templates: name -> `FreeFnInfo` (with `type_params`)
    pub(crate) generic_fn_templates: IndexMap<String, FreeFnInfo>,
    /// Cache of monomorphized function bodies: `mangled_name` -> `FreeFnInfo`
    pub(crate) monomorphized_fns: IndexMap<String, FreeFnInfo>,
    /// Trait definitions: `trait_name` -> `TraitInfo`
    pub(crate) trait_registry: IndexMap<String, TraitInfo>,
    /// Trait implementations: (`type_name`, `trait_name`) -> `TraitImplInfo`
    pub(crate) trait_impls: IndexMap<(String, String), TraitImplInfo>,
    /// Inherent methods: `type_name` -> [methods]
    pub(crate) inherent_methods: IndexMap<String, Vec<InherentMethod>>,
    /// Current Self type (set when inside an impl block)
    pub(crate) _self_type: Option<String>,
    /// Operator traits imported from `std::ops` (e.g., "Add", "Sub").
    /// Only these traits are eligible for operator overloading dispatch.
    pub(crate) std_ops_traits: HashSet<String>,
    /// Type hint from assignment target, used for generic return-type inference.
    /// Set before lowering the RHS of a typed variable assignment, cleared after.
    pub(crate) type_hint: Option<EvmType>,
    /// `TypeSig` hint from assignment target, used to disambiguate generic struct instantiation.
    /// Set before lowering the RHS of a typed variable declaration, cleared after.
    pub(crate) type_sig_hint: Option<edge_ast::ty::TypeSig>,
    /// Compiler warnings collected during lowering
    pub(crate) warnings: Vec<edge_diagnostics::Diagnostic>,
}

impl Default for AstToEgglog {
    fn default() -> Self {
        Self::new()
    }
}

impl AstToEgglog {
    /// Create a new lowering context.
    pub fn new() -> Self {
        let dummy_ctx = EvmContext::InFunction("__init__".to_owned());
        Self {
            scopes: vec![Scope::new()],
            current_state: Rc::new(EvmExpr::Arg(
                EvmType::Base(EvmBaseType::StateT),
                dummy_ctx.clone(),
            )),
            current_ctx: dummy_ctx,
            next_storage_slot: 0,
            next_transient_slot: 0,
            storage_fields: Vec::new(),
            contract_functions: Vec::new(),
            free_fn_bodies: Vec::new(),
            lowered_functions: Vec::new(),
            events: IndexMap::new(),
            inline_depth: 0,
            loop_scopes: Vec::new(),
            inline_counter: 0,
            inline_prefix: String::new(),
            type_param_subst: HashMap::new(),
            union_types: IndexMap::new(),
            struct_types: IndexMap::new(),
            type_aliases: IndexMap::new(),
            storage_array_fields: IndexMap::new(),
            next_region_id: 0,
            region_var_map: IndexMap::new(),
            last_composite_alloc: None,
            module_prefixes: HashSet::new(),
            generic_type_templates: IndexMap::new(),
            generic_impl_blocks: IndexMap::new(),
            monomorphized_types: IndexMap::new(),
            generic_fn_templates: IndexMap::new(),
            monomorphized_fns: IndexMap::new(),
            trait_registry: IndexMap::new(),
            trait_impls: IndexMap::new(),
            inherent_methods: IndexMap::new(),
            _self_type: None,
            std_ops_traits: HashSet::new(),
            type_hint: None,
            type_sig_hint: None,
            warnings: Vec::new(),
        }
    }

    /// Allocate a symbolic memory region of `size_words` 32-byte words.
    /// Returns an `RcExpr` representing the region's base address (a `MemRegion` node).
    /// Concrete byte offsets are assigned later by `mem_region::assign_program_offsets`.
    pub(crate) fn alloc_region(&mut self, size_words: usize) -> RcExpr {
        let id = self.next_region_id;
        self.next_region_id += 1;
        crate::ast_helpers::mem_region(id, size_words as i64)
    }

    /// Allocate a fresh region ID without creating a `MemRegion` node.
    /// Used for symbolic field access tracking on &dm struct instances.
    pub(crate) const fn fresh_region_id(&mut self) -> i64 {
        let id = self.next_region_id;
        self.next_region_id += 1;
        id
    }

    /// Extract the type name and type args from a Named type sig, unwrapping Pointer wrappers.
    /// Returns (`base_name`, `type_args`), e.g., ("Map", [addr, u256]) from `&s Map<addr, u256>`.
    fn extract_named_type(
        type_sig: &edge_ast::ty::TypeSig,
    ) -> Option<(String, Vec<edge_ast::ty::TypeSig>)> {
        match type_sig {
            edge_ast::ty::TypeSig::Named(name, args) => Some((name.name.clone(), args.clone())),
            edge_ast::ty::TypeSig::Pointer(_, inner) => Self::extract_named_type(inner),
            _ => None,
        }
    }

    /// Lower an entire program.
    pub fn lower_program(&mut self, program: &edge_ast::Program) -> Result<EvmProgram, IrError> {
        let t_lower = std::time::Instant::now();
        let mut contracts = Vec::new();
        let mut free_functions = Vec::new();

        // Collect module prefixes from `use std::math`-style imports (whole module).
        // These allow `math::mul_div_down(...)` to resolve to `mul_div_down`.
        for stmt in &program.stmts {
            if let edge_ast::Stmt::ModuleImport(import) = stmt {
                // A whole-module import has no path (e.g., `use std::math;`)
                // or imports all (`use std::math::*;`).
                // In these cases, the last segment is the module name prefix.
                let is_whole_module =
                    matches!(&import.path, None | Some(edge_ast::ImportPath::All));
                if is_whole_module {
                    // The module prefix is the last segment.
                    // For `use std::math;`, segments=["math"], path=None → prefix="math"
                    // For `use std::tokens::erc20;`, segments=["tokens","erc20"], path=None → prefix="erc20"
                    let prefix = if !import.segments.is_empty() {
                        import.segments.last().unwrap().name.clone()
                    } else {
                        import.root.name.clone()
                    };
                    self.module_prefixes.insert(prefix);
                }
            }
        }

        // Detect `use std::ops::X;` imports to register operator traits.
        // Only traits imported from std::ops are eligible for operator overloading.
        let known_ops = [
            "Add",
            "Sub",
            "Mul",
            "Div",
            "Mod",
            "Eq",
            "Ord",
            "UnsafeAdd",
            "UnsafeSub",
            "UnsafeMul",
            "UniqueSlot",
            "Sload",
            "Sstore",
            "Index",
            "Mstore",
            "Mload",
            "Mcopy",
        ];
        // Storage/hashing traits are fundamental (auto-imported from globals).
        // Always enable them so compiler-provided impls work without explicit `use`.
        for name in [
            "UniqueSlot",
            "Sload",
            "Sstore",
            "Index",
            "Mstore",
            "Mload",
            "Mcopy",
            "UnsafeAdd",
            "UnsafeSub",
            "UnsafeMul",
        ] {
            self.std_ops_traits.insert(name.to_string());
        }
        for stmt in &program.stmts {
            if let edge_ast::Stmt::ModuleImport(import) = stmt {
                if import.root.name == "std" {
                    let is_ops_module =
                        import.segments.len() == 1 && import.segments[0].name == "ops";
                    if is_ops_module {
                        match &import.path {
                            // `use std::ops::Add;` — single symbol
                            Some(edge_ast::ImportPath::Ident(ident)) => {
                                if known_ops.contains(&ident.name.as_str()) {
                                    self.std_ops_traits.insert(ident.name.clone());
                                }
                            }
                            // `use std::ops::*;` or `use std::ops;` — all ops
                            None | Some(edge_ast::ImportPath::All) => {
                                for name in &known_ops {
                                    self.std_ops_traits.insert((*name).to_string());
                                }
                            }
                            // `use std::ops::{Add, Sub};` — nested
                            Some(edge_ast::ImportPath::Nested(items)) => {
                                for item in items {
                                    if let edge_ast::ImportPath::Ident(ident) = item {
                                        if known_ops.contains(&ident.name.as_str()) {
                                            self.std_ops_traits.insert(ident.name.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Register compiler-provided trait impls for primitive types so that
        // trait bound validation in monomorphize_type() passes for types like
        // `Map<addr, u256>` which requires `addr: UniqueSlot` and `u256: Sload & Sstore`.
        {
            let primitive_types = [
                "u256", "u248", "u240", "u232", "u224", "u216", "u208", "u200", "u192", "u184",
                "u176", "u168", "u160", "u152", "u144", "u136", "u128", "u120", "u112", "u104",
                "u96", "u88", "u80", "u72", "u64", "u56", "u48", "u40", "u32", "u24", "u16", "u8",
                "i256", "i248", "i240", "i232", "i224", "i216", "i208", "i200", "i192", "i184",
                "i176", "i168", "i160", "i152", "i144", "i136", "i128", "i120", "i112", "i104",
                "i96", "i88", "i80", "i72", "i64", "i56", "i48", "i40", "i32", "i24", "i16", "i8",
                "address", "bool", "b32",
            ];
            let primitive_traits = ["UniqueSlot", "Sload", "Sstore"];
            for prim in &primitive_types {
                for trait_name in &primitive_traits {
                    // Empty methods — compiler-provided dispatch handles actual codegen
                    self.trait_impls.insert(
                        (prim.to_string(), trait_name.to_string()),
                        TraitImplInfo {
                            methods: IndexMap::new(),
                            trait_type_args: Vec::new(),
                            span: edge_types::span::Span::EOF,
                        },
                    );
                }
            }
        }

        // First pass: collect event declarations and free/comptime function bodies.
        // Free/comptime functions must be collected before const evaluation
        // because constants may call them (e.g. `const BASE_FEE = base_fee()`).
        for stmt in &program.stmts {
            match stmt {
                edge_ast::Stmt::EventDecl(event) => {
                    let params = event
                        .fields
                        .iter()
                        .map(|f| (f.name.name.clone(), f.indexed, f.ty.clone()))
                        .collect();
                    self.events.insert(event.name.name.clone(), params);
                }
                edge_ast::Stmt::FnAssign(fn_decl, body) => {
                    let params = fn_decl
                        .params
                        .iter()
                        .map(|(id, ty)| (id.name.clone(), ty.clone()))
                        .collect();
                    let info = FreeFnInfo {
                        name: fn_decl.name.name.clone(),
                        params,
                        returns: fn_decl.returns.clone(),
                        body: body.clone(),
                        is_comptime: false,
                        type_params: fn_decl.type_params.clone(),
                    };
                    if fn_decl.type_params.is_empty() {
                        self.free_fn_bodies.push(info);
                    } else {
                        // Generic function — store as template, don't add to free_fn_bodies yet
                        self.generic_fn_templates
                            .insert(fn_decl.name.name.clone(), info);
                    }
                }
                edge_ast::Stmt::ComptimeFn(fn_decl, body) => {
                    let params = fn_decl
                        .params
                        .iter()
                        .map(|(id, ty)| (id.name.clone(), ty.clone()))
                        .collect();
                    self.free_fn_bodies.push(FreeFnInfo {
                        name: fn_decl.name.name.clone(),
                        params,
                        returns: fn_decl.returns.clone(),
                        body: body.clone(),
                        is_comptime: true,
                        type_params: fn_decl.type_params.clone(),
                    });
                }
                _ => {}
            }
        }

        // Second pass: collect top-level constants into scope
        // so they're visible to free functions and contracts
        for stmt in &program.stmts {
            if let edge_ast::Stmt::ConstAssign(const_decl, expr, _span) = stmt {
                let val = self.lower_expr(expr)?;
                let ty = const_decl
                    .ty
                    .as_ref()
                    .map(|ts| self.lower_type_sig(ts))
                    .unwrap_or(EvmType::Base(EvmBaseType::UIntT(256)));
                let binding = VarBinding {
                    value: Rc::clone(&val),
                    location: DataLocation::Stack,
                    storage_slot: None,
                    _ty: ty,
                    let_bind_name: None,
                    composite_type: None,
                    composite_base: None,
                    composite_type_args: Vec::new(),
                    is_dynamic_memory: false,
                    region_id: None,
                };
                self.scopes
                    .last_mut()
                    .expect("scope stack empty")
                    .bindings
                    .insert(const_decl.name.name.clone(), binding);
            }
        }

        // Third pass: collect type aliases and union/enum/struct type declarations
        for stmt in &program.stmts {
            if let edge_ast::Stmt::TypeAssign(_type_decl, type_sig, _span) = stmt {
                // Store ALL type aliases for resolution (Named → concrete type)
                self.type_aliases
                    .insert(_type_decl.name.name.clone(), type_sig.clone());

                // If the type has type params, store as generic template
                if !_type_decl.type_params.is_empty() {
                    let template = GenericTypeTemplate {
                        type_params: _type_decl.type_params.clone(),
                        type_sig: type_sig.clone(),
                    };
                    self.generic_type_templates
                        .insert(_type_decl.name.name.clone(), template);
                    // Don't register in struct_types/union_types yet — will be monomorphized on use
                    continue;
                }

                if let edge_ast::ty::TypeSig::Union(members) = type_sig {
                    let variants: Vec<(String, bool)> = members
                        .iter()
                        .map(|m| (m.name.name.clone(), m.inner.is_some()))
                        .collect();
                    self.union_types
                        .insert(_type_decl.name.name.clone(), variants);
                } else if let edge_ast::ty::TypeSig::Struct(fields) = type_sig {
                    let field_info: Vec<(String, EvmType)> = fields
                        .iter()
                        .map(|f| (f.name.name.clone(), self.lower_type_sig(&f.ty)))
                        .collect();
                    self.struct_types.insert(
                        _type_decl.name.name.clone(),
                        StructTypeInfo::unpacked(field_info),
                    );
                } else if let edge_ast::ty::TypeSig::PackedStruct(fields) = type_sig {
                    let field_info: Vec<(String, EvmType)> = fields
                        .iter()
                        .map(|f| (f.name.name.clone(), self.lower_type_sig(&f.ty)))
                        .collect();
                    self.struct_types.insert(
                        _type_decl.name.name.clone(),
                        StructTypeInfo::packed(field_info),
                    );
                }
            }
        }

        // Fourth pass: collect trait declarations and impl blocks
        for stmt in &program.stmts {
            match stmt {
                edge_ast::Stmt::TraitDecl(decl, _span) => {
                    let mut required_methods = Vec::new();
                    let mut default_methods = Vec::new();
                    for item in &decl.items {
                        match item {
                            edge_ast::item::TraitItem::FnDecl(fn_decl) => {
                                required_methods.push((fn_decl.name.name.clone(), fn_decl.clone()));
                            }
                            edge_ast::item::TraitItem::FnAssign(fn_decl, body) => {
                                default_methods.push((
                                    fn_decl.name.name.clone(),
                                    fn_decl.clone(),
                                    body.clone(),
                                ));
                            }
                            _ => {}
                        }
                    }
                    self.trait_registry.insert(
                        decl.name.name.clone(),
                        TraitInfo {
                            supertraits: decl.supertraits.iter().map(|s| s.name.clone()).collect(),
                            required_methods,
                            default_methods,
                        },
                    );
                }
                edge_ast::Stmt::ImplBlock(impl_block) => {
                    let type_name = impl_block.ty_name.name.clone();

                    // Store generic impl blocks for monomorphization.
                    // Skip normal registration for generic types — their methods
                    // are registered during monomorphization under the mangled name.
                    let is_generic = !impl_block.type_params.is_empty()
                        || self.generic_type_templates.contains_key(&type_name);
                    if is_generic {
                        let trait_name =
                            impl_block.trait_impl.as_ref().map(|(n, _)| n.name.clone());
                        let trait_type_params = impl_block
                            .trait_impl
                            .as_ref()
                            .map(|(_, params)| params.clone())
                            .unwrap_or_default();
                        self.generic_impl_blocks
                            .entry(type_name.clone())
                            .or_default()
                            .push(GenericImplBlock {
                                type_params: impl_block.type_params.clone(),
                                trait_impl: trait_name,
                                trait_type_params,
                                items: impl_block.items.clone(),
                            });
                    }

                    // For generic impl blocks, don't register unsubstituted methods.
                    // They'll be registered under the mangled name during monomorphization.
                    if is_generic {
                        // Skip normal processing
                    } else if let Some((ref trait_name, _)) = impl_block.trait_impl {
                        // Trait impl — collect methods and validate against trait definition
                        let mut methods = IndexMap::new();
                        for item in &impl_block.items {
                            if let edge_ast::item::ImplItem::FnAssign(fn_decl, body) = item {
                                methods.insert(
                                    fn_decl.name.name.clone(),
                                    (fn_decl.clone(), body.clone()),
                                );
                            }
                        }

                        // Validate: all required trait methods must be provided
                        // (default methods are auto-injected if missing)
                        if let Some(trait_info) = self.trait_registry.get(&trait_name.name) {
                            // Auto-inject default methods that aren't overridden
                            for (name, fn_decl, body) in &trait_info.default_methods {
                                if !methods.contains_key(name) {
                                    methods.insert(name.clone(), (fn_decl.clone(), body.clone()));
                                }
                            }

                            // Check for truly missing required methods
                            let missing: Vec<&(String, edge_ast::item::FnDecl)> = trait_info
                                .required_methods
                                .iter()
                                .filter(|(name, _)| !methods.contains_key(name))
                                .collect();
                            if !missing.is_empty() {
                                let missing_names: Vec<&str> =
                                    missing.iter().map(|(n, _)| n.as_str()).collect();
                                let mut diag = edge_diagnostics::Diagnostic::error(format!(
                                    "not all trait items implemented, missing: `{}`",
                                    missing_names.join("`, `"),
                                ));
                                // Add trait method labels first (earlier in file)
                                for (name, fn_decl) in &missing {
                                    diag = diag.with_help_label(
                                        fn_decl.span.clone(),
                                        format!("`{name}` from trait"),
                                    );
                                }
                                // Then the impl block label (the primary error site)
                                diag = diag.with_label(
                                    impl_block.span.clone(),
                                    format!(
                                        "missing `{}` in implementation",
                                        missing_names.join("`, `"),
                                    ),
                                );
                                return Err(IrError::Diagnostic(diag));
                            }
                        }

                        // Extract trait type args from the impl declaration
                        let trait_type_args: Vec<edge_ast::ty::TypeSig> = impl_block
                            .trait_impl
                            .as_ref()
                            .map(|(_, params)| {
                                params
                                    .iter()
                                    .map(|p| {
                                        edge_ast::ty::TypeSig::Named(p.name.clone(), Vec::new())
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        self.trait_impls.insert(
                            (type_name, trait_name.name.clone()),
                            TraitImplInfo {
                                methods,
                                trait_type_args,
                                span: impl_block.span.clone(),
                            },
                        );
                    } else {
                        // Inherent impl
                        let methods: Vec<InherentMethod> = impl_block
                            .items
                            .iter()
                            .filter_map(|item| {
                                if let edge_ast::item::ImplItem::FnAssign(fn_decl, body) = item {
                                    Some(InherentMethod {
                                        fn_decl: fn_decl.clone(),
                                        body: body.clone(),
                                    })
                                } else {
                                    None
                                }
                            })
                            .collect();
                        self.inherent_methods
                            .entry(type_name)
                            .or_default()
                            .extend(methods);
                    }
                }
                _ => {}
            }
        }

        // Supertrait validation: check that all supertraits are implemented
        // (must run after all impls are registered in pass 4)
        for ((type_name, trait_name), impl_info) in &self.trait_impls {
            if let Some(trait_info) = self.trait_registry.get(trait_name) {
                for supertrait in &trait_info.supertraits {
                    if !self
                        .trait_impls
                        .contains_key(&(type_name.clone(), supertrait.clone()))
                    {
                        return Err(IrError::Diagnostic(
                            edge_diagnostics::Diagnostic::error(format!(
                                "the trait `{trait_name}` requires `{supertrait}` to be implemented for `{type_name}`",
                            ))
                            .with_label(
                                impl_info.span.clone(),
                                format!(
                                    "`{type_name}` implements `{trait_name}` but not `{supertrait}`",
                                ),
                            )
                            .with_note(format!(
                                "add `impl {type_name}: {supertrait} {{ ... }}` before this impl",
                            )),
                        ));
                    }
                }
            }
        }

        // Fifth pass: eagerly monomorphize generic types used with concrete type args
        // anywhere in the program (function params, return types, variable decls, etc.)
        tracing::debug!("    lower_program passes 1-4: {:?}", t_lower.elapsed());
        let t_phase = std::time::Instant::now();
        self.monomorphize_all_type_usages(program)?;
        tracing::debug!("    monomorphize_all: {:?}", t_phase.elapsed());

        // Save top-level const bindings to inject into each contract scope
        let toplevel_consts: IndexMap<String, VarBinding> = self
            .scopes
            .last()
            .map(|s| s.bindings.clone())
            .unwrap_or_default();

        // Collect free function declarations for potential synthetic contract
        let mut fn_stmts: Vec<(&edge_ast::FnDecl, &edge_ast::CodeBlock)> = Vec::new();

        let t_phase = std::time::Instant::now();
        for stmt in &program.stmts {
            match stmt {
                edge_ast::Stmt::ContractDecl(contract) => {
                    let ir_contract = self.lower_contract(contract, &toplevel_consts)?;
                    contracts.push(ir_contract);
                }
                edge_ast::Stmt::FnAssign(fn_decl, body) => {
                    fn_stmts.push((fn_decl, body));
                }
                // Skip other top-level items (type aliases, traits, events already collected, consts already collected)
                _ => {}
            }
        }

        // If there are free functions but no contracts, wrap them in a synthetic contract
        // so the dispatcher/deployment pipeline can generate deployable bytecode.
        if contracts.is_empty() && !fn_stmts.is_empty() {
            let synthetic = self.create_synthetic_contract(&fn_stmts, &toplevel_consts)?;
            contracts.push(synthetic);
        } else {
            // Otherwise, lower free functions standalone
            // Skip generic functions — they're stored as templates and only
            // lowered when monomorphized at call sites.
            for (fn_decl, body) in &fn_stmts {
                if !fn_decl.type_params.is_empty() {
                    continue;
                }
                let ir_fn = self.lower_function(fn_decl, body)?;
                free_functions.push(ir_fn);
            }
        }

        tracing::debug!("    lower_contracts+fns: {:?}", t_phase.elapsed());
        Ok(EvmProgram {
            contracts,
            free_functions,
            warnings: std::mem::take(&mut self.warnings),
        })
    }

    /// Lower a contract declaration.
    fn lower_contract(
        &mut self,
        contract: &edge_ast::ContractDecl,
        toplevel_consts: &IndexMap<String, VarBinding>,
    ) -> Result<EvmContract, IrError> {
        // Reset storage layout for this contract
        self.next_storage_slot = 0;
        self.next_transient_slot = 0;
        self.storage_fields.clear();
        // Start with a fresh scope, inheriting top-level consts
        let mut base_scope = Scope::new();
        for (name, binding) in toplevel_consts {
            base_scope.bindings.insert(name.clone(), binding.clone());
        }
        self.scopes = vec![base_scope];

        let contract_name = contract.name.name.clone();

        // Assign storage slots to fields
        for (ident, type_sig) in &contract.fields {
            let location = Self::extract_data_location(type_sig);

            // Check if this is a fixed-size array type (allocate N slots)
            let resolved_ty = self.resolve_type_alias(type_sig).clone();
            let array_len = match &resolved_ty {
                edge_ast::ty::TypeSig::Array(_, len_expr)
                | edge_ast::ty::TypeSig::PackedArray(_, len_expr) => {
                    Self::extract_array_length(len_expr)
                }
                edge_ast::ty::TypeSig::Pointer(_, inner) => {
                    let inner_resolved = self.resolve_type_alias(inner).clone();
                    match &inner_resolved {
                        edge_ast::ty::TypeSig::Array(_, len_expr)
                        | edge_ast::ty::TypeSig::PackedArray(_, len_expr) => {
                            Self::extract_array_length(len_expr)
                        }
                        _ => None,
                    }
                }
                _ => None,
            };

            let slot_count = array_len.unwrap_or(1);
            let slot = match location {
                DataLocation::Transient => {
                    let s = self.next_transient_slot;
                    self.next_transient_slot += slot_count;
                    s
                }
                _ => {
                    let s = self.next_storage_slot;
                    self.next_storage_slot += slot_count;
                    s
                }
            };
            let ty = self.lower_type_sig(type_sig);

            // Register storage array fields for direct slot-based access
            if let Some(n) = array_len {
                self.storage_array_fields
                    .insert(ident.name.clone(), (slot, n));
            }

            // Create storage field IR node
            let field_ir = ast_helpers::storage_field(ident.name.clone(), slot, ty.clone());
            self.storage_fields.push(field_ir);

            // Check if the field type resolves to a packed struct
            let mut composite_type = self.resolve_storage_packed_struct_type(type_sig);

            // For generic named types (e.g., Map<K,V>), set composite_type to
            // the monomorphized name so method dispatch finds concrete methods.
            let mut composite_type_args = Vec::new();
            if composite_type.is_none() {
                if let Some((name, args)) = Self::extract_named_type(type_sig) {
                    if !args.is_empty() {
                        // Use monomorphized name (e.g., "Map__address_u256")
                        if let Ok(mangled) = self.try_monomorphize_named_type(&name, &args, None) {
                            composite_type = mangled;
                        } else {
                            composite_type = Some(name);
                        }
                    } else {
                        composite_type = Some(name);
                    }
                    composite_type_args = args;
                }
            }

            // Register in scope with the correct location
            let binding = VarBinding {
                value: ast_helpers::const_int(
                    slot as i64,
                    EvmContext::InFunction(contract_name.clone()),
                ),
                location,
                storage_slot: Some(slot),
                _ty: ty,
                let_bind_name: None,
                composite_type,
                composite_base: None,
                composite_type_args,
                is_dynamic_memory: false,
                region_id: None,
            };
            self.scopes
                .last_mut()
                .expect("scope stack empty")
                .bindings
                .insert(ident.name.clone(), binding);
        }

        // Process contract-level constants
        for (const_decl, expr) in &contract.consts {
            let val = self.lower_expr(expr)?;
            let ty = const_decl
                .ty
                .as_ref()
                .map(|ts| self.lower_type_sig(ts))
                .unwrap_or(EvmType::Base(EvmBaseType::UIntT(256)));
            let binding = VarBinding {
                value: Rc::clone(&val),
                location: DataLocation::Stack,
                storage_slot: None,
                _ty: ty,
                let_bind_name: None,
                composite_type: None,
                composite_base: None,
                composite_type_args: Vec::new(),
                is_dynamic_memory: false,
                region_id: None,
            };
            self.scopes
                .last_mut()
                .expect("scope stack empty")
                .bindings
                .insert(const_decl.name.name.clone(), binding);
        }

        // Collect internal functions for call resolution
        self.contract_functions.clear();
        self.lowered_functions.clear();
        for fn_decl in &contract.functions {
            if let Some(body) = &fn_decl.body {
                let params = fn_decl
                    .params
                    .iter()
                    .map(|(id, ty)| (id.name.clone(), ty.clone()))
                    .collect();
                let returns = fn_decl.returns.clone();
                self.contract_functions.push((
                    fn_decl.name.name.clone(),
                    params,
                    returns,
                    body.clone(),
                ));
            }
        }

        // Lower contract function bodies
        let mut fn_bodies: Vec<(&edge_ast::ContractFnDecl, Option<RcExpr>)> = Vec::new();
        for fn_decl in &contract.functions {
            if let Some(body) = &fn_decl.body {
                let t_fn = std::time::Instant::now();
                let body_ir = self.lower_contract_fn_body(&contract_name, fn_decl, body)?;
                tracing::debug!("      lower_fn {}: {:?}", fn_decl.name.name, t_fn.elapsed());
                fn_bodies.push((fn_decl, Some(body_ir)));
            } else {
                fn_bodies.push((fn_decl, None));
            }
        }

        // Build dispatcher (runtime entry point) with inlined function bodies
        let t_disp = std::time::Instant::now();
        let runtime = self.build_dispatcher(&contract_name, &fn_bodies)?;
        tracing::debug!("      build_dispatcher: {:?}", t_disp.elapsed());

        // Internal functions are stored separately (not Concat'd to runtime)
        // so they survive halting-DCE in the cleanup pass.
        let internal_functions: Vec<RcExpr> = self.lowered_functions.clone();

        // Constructor: EVM storage is zero-initialized, so no SSTOREs needed.
        // Transient fields are also auto-zeroed per EIP-1153 at the start of each tx.
        let constructor_ctx = EvmContext::InFunction(format!("{contract_name}::constructor"));
        let constructor = ast_helpers::empty(EvmType::Base(EvmBaseType::UnitT), constructor_ctx);

        Ok(EvmContract {
            name: contract_name,
            storage_fields: self.storage_fields.clone(),
            constructor,
            runtime,
            internal_functions,
            memory_high_water: 0, // Set later by mem_region::assign_program_offsets
        })
    }

    /// Create a synthetic contract from free functions.
    ///
    /// When a file has only free functions and no explicit contract declaration,
    /// this wraps them in a synthetic contract so the dispatcher/deployment pipeline
    /// can generate deployable bytecode.
    fn create_synthetic_contract(
        &mut self,
        fn_stmts: &[(&edge_ast::FnDecl, &edge_ast::CodeBlock)],
        toplevel_consts: &IndexMap<String, VarBinding>,
    ) -> Result<EvmContract, IrError> {
        use edge_ast::Ident;

        // Build a synthetic ContractDecl with free functions as public contract functions
        let contract_functions: Vec<edge_ast::ContractFnDecl> = fn_stmts
            .iter()
            .map(|(fn_decl, body)| edge_ast::ContractFnDecl {
                name: fn_decl.name.clone(),
                params: fn_decl.params.clone(),
                returns: fn_decl.returns.clone(),
                is_pub: true,
                is_ext: false,
                is_mut: fn_decl.is_mut,
                body: Some((*body).clone()),
                span: fn_decl.span.clone(),
            })
            .collect();

        let synthetic_contract = edge_ast::ContractDecl {
            name: Ident {
                name: "__Module__".to_owned(),
                span: edge_types::span::Span::default(),
            },
            fields: Vec::new(),
            consts: Vec::new(),
            functions: contract_functions,
            span: edge_types::span::Span::default(),
        };

        self.lower_contract(&synthetic_contract, toplevel_consts)
    }
}

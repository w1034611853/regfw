//! Declaration DSL (C++ `include/regfw/dsl.hpp`): entities described by
//! constant descriptor tables and devices composed from them.
//!
//! - [`reg_entity!`](crate::reg_entity) declares the registers of one entity;
//! - [`reg_device!`](crate::reg_device) declares the entities of a device and
//!   its address views.
//!
//! Each entity expands to a `const` table and one call into the non-generic
//! engine, so nothing is monomorphized per register.
//!
//! ```
//! use register_framework::{
//!     address_space, at, entity, reg_access_fields, reg_device, reg_entity, space, view, Access, FieldKey,
//!     RegisterBank, ResetScope, ResetScopeKind,
//! };
//!
//! reg_access_fields! {
//!     pub LOGICAL_POOL: FieldKey<LogicalTag, u32> = "logical_pool";
//!     pub PHYSICAL_POOL: FieldKey<PhysicalTag, u32> = "physical_pool";
//! }
//!
//! reg_entity! {
//!     /// Registers of one queue.
//!     pub struct QueueRegs<Ctx: 'static = ()> {
//!         pub enable: u32 = at(0x00).reset(0);
//!         pub status: u32 = at(0x04).access(Access::Ro);
//!         /// `queue[1][2]` is at 0x100 + 0x20 + 2 * 4.
//!         pub queue: u32 = at(0x100).array(&[2, 4], &[0x20, 4]);
//!         pub descriptor: u64 = at(0x200);
//!
//!         groups {
//!             /// The logical pool selects the physical queue.
//!             pub POOLS: AccessGroup = {
//!                 members: [queue],
//!                 coordinates: [dim(LOGICAL_POOL, 1)],
//!                 derive: [map_index(LOGICAL_POOL, PHYSICAL_POOL).using_resolver(PHYSICAL_POOL)
//!                              .otherwise_passthrough()],
//!             };
//!         }
//!     }
//! }
//!
//! reg_device! {
//!     /// A device with one PF and eight VFs.
//!     pub struct DeviceRegs<Ctx: 'static = ()> {
//!         entities {
//!             pub pf: QueueRegs<Ctx> = entity().reset_scope(ResetScope::PF);
//!         }
//!         repeat_entities {
//!             pub vf: [QueueRegs<Ctx>; 8] = entity().reset_per_instance(ResetScopeKind::Vf);
//!         }
//!         layout |dev| {
//!             address_space("DEV").map(&view("DEVICE", 0x10000).map_entity(&dev.pf, 0, 0), 0, 0)
//!         }
//!     }
//! }
//!
//! let mut bank: RegisterBank<DeviceRegs> =
//!     RegisterBank::build(space().name("DEV"), DeviceRegs::<()>::create).unwrap();
//! // Keyed resolvers are bound after the registers exist and before `finish`.
//! bank.map_mut()
//!     .bind_index_resolver(PHYSICAL_POOL, |_: &mut (), _: u32, logical: u32| Ok((logical + 1) % 4))
//!     .unwrap();
//! bank.finish().unwrap();
//! assert_eq!(bank.regs().vf[7].enable.read(), 0);
//! // Nine entities of four registers.
//! assert_eq!(bank.map().entity_count(), 36);
//! // The view maps the PF entity at 0, so `status` sits at 0x04.
//! assert_eq!(bank.map().read(0x04), 0);
//! ```

use crate::entity::{Coordinate, NodePtr, RegDesc};
use crate::map_core::{ConditionDecl, DerivationDecl, GroupSpec, MapCore, RegisterMap, ResolverDecl};
use crate::types::*;
use crate::view::{EntityBundleInfo, EntityRef};

// ---------------------------------------------------------------------------
// Static descriptions
// ---------------------------------------------------------------------------

/// Descriptor of a register at `offset`, to continue with its policies and
/// array shape. A `reg_entity!` field sets the register's width from its type
/// and its name from the field.
pub const fn at(offset: u64) -> RegDesc {
    RegDesc::new("", offset, 32)
}

/// A typed access key reduced to a constant: its identity, its name and the
/// width of its value.
#[derive(Clone, Copy)]
pub struct FieldDesc {
    pub id: FieldKeyId,
    pub name: &'static str,
    /// Value width in bits.
    pub bits: u8,
}

impl FieldDesc {
    /// The key `key` names.
    pub const fn key<Tag: 'static, V: RegisterRaw>(key: &FieldKey<Tag, V>) -> Self {
        Self {
            id: key.id(),
            name: key.name,
            bits: V::BITS as u8,
        }
    }
}

/// One coordinate an access group publishes: the element's coordinate along a
/// dimension, or the resolved identity.
#[derive(Clone, Copy)]
pub struct CoordinateDesc {
    pub field: FieldDesc,
    pub dimension: u8,
    pub identity: bool,
}

/// The element's coordinate along `dimension`, published as `key`.
pub const fn dim<Tag: 'static, V: RegisterRaw>(key: FieldKey<Tag, V>, dimension: u8) -> CoordinateDesc {
    CoordinateDesc {
        field: FieldDesc::key(&key),
        dimension,
        identity: false,
    }
}

/// The resolved identity of the access, published as `key`.
pub const fn ident<Tag: 'static>(key: FieldKey<Tag, u32>) -> CoordinateDesc {
    CoordinateDesc {
        field: FieldDesc::key(&key),
        dimension: u8::MAX,
        identity: true,
    }
}

/// One index rule of an access group: the coordinate `source` selects the
/// element through `output`. Build it with [`map_index`].
#[derive(Clone, Copy)]
pub struct IndexRuleDesc {
    source: FieldDesc,
    output: FieldDesc,
    when_identity_domain: Option<u32>,
    resolver: Option<FieldDesc>,
    otherwise: Option<FieldDesc>,
    passthrough: bool,
    metadata_only: bool,
}

/// Derives the element index from the coordinate `source` into `output`.
pub const fn map_index<S: 'static, O: 'static>(source: FieldKey<S, u32>, output: FieldKey<O, u32>) -> IndexRuleDesc {
    IndexRuleDesc {
        source: FieldDesc::key(&source),
        output: FieldDesc::key(&output),
        when_identity_domain: None,
        resolver: None,
        otherwise: None,
        passthrough: false,
        metadata_only: false,
    }
}

impl IndexRuleDesc {
    /// Applies only to accesses that carry an identity of `domain`.
    pub const fn when_identity_domain(mut self, domain: u32) -> Self {
        self.when_identity_domain = Some(domain);
        self
    }

    /// Resolves through the index resolver bound to `key` on the map.
    pub const fn using_resolver<Tag: 'static>(mut self, key: FieldKey<Tag, u32>) -> Self {
        self.resolver = Some(FieldDesc::key(&key));
        self
    }

    /// Keeps the logical index when the condition fails.
    pub const fn otherwise_passthrough(mut self) -> Self {
        self.passthrough = true;
        self.otherwise = None;
        self
    }

    /// Takes the index of the access field `fallback` when the condition fails.
    pub const fn otherwise<Tag: 'static>(mut self, fallback: FieldKey<Tag, u32>) -> Self {
        self.otherwise = Some(FieldDesc::key(&fallback));
        self.passthrough = false;
        self
    }

    /// Publishes the derived index as an access field without moving the element.
    pub const fn metadata_only(mut self) -> Self {
        self.metadata_only = true;
        self
    }
}

/// Static description of one access group: the registers that run it, the
/// coordinates it publishes and how it derives the element index.
pub struct AccessGroupDesc {
    pub name: &'static str,
    /// Member registers, by field name.
    pub members: &'static [&'static str],
    pub coordinates: &'static [CoordinateDesc],
    pub derive: &'static [IndexRuleDesc],
}

/// Static description of one entity: its registers and its access groups.
pub struct EntityDesc {
    pub registers: &'static [RegDesc],
    pub groups: &'static [AccessGroupDesc],
}

impl AccessGroupDesc {
    /// Resolves the members of this description among `nodes`, the registers
    /// `registers` created, and binds the resolver slots on `core`.
    pub(crate) fn describe<'a>(
        &self,
        registers: &[RegDesc],
        nodes: &[NodePtr],
        core: &mut MapCore,
    ) -> Result<GroupSpec<'a>, Error> {
        let invalid =
            |what: std::fmt::Arguments<'_>| Error::configuration(format!("access group {}: {what}", self.name));
        let mut members = Vec::with_capacity(self.members.len());
        for &member in self.members {
            let index = registers
                .iter()
                .position(|register| register.name == member)
                .ok_or_else(|| invalid(format_args!("member `{member}` is not a register of the entity")))?;
            members.push(nodes[index]);
        }
        let mut derivations = Vec::with_capacity(self.derive.len());
        for rule in self.derive {
            let Some(resolver) = rule.resolver else {
                return Err(invalid(format_args!(
                    "{} -> {} has no resolver",
                    rule.source.name, rule.output.name
                )));
            };
            let source = rule.source;
            derivations.push(
                DerivationDecl {
                    source: Some(source),
                    output: rule.output,
                    condition: rule.when_identity_domain.map(ConditionDecl::IdentityDomain),
                    resolver: Some(ResolverDecl::Slot(resolver)),
                    fallback: rule.otherwise,
                    passthrough: rule.passthrough,
                    metadata_only: rule.metadata_only,
                }
                .resolve(source, core),
            );
        }
        let coordinates = self
            .coordinates
            .iter()
            .map(|coordinate| Coordinate {
                key: coordinate.field,
                dimension: coordinate.dimension,
                identity: coordinate.identity,
            })
            .collect();
        Ok(GroupSpec {
            name: self.name,
            members,
            coordinates,
            derivations,
        })
    }
}

// ---------------------------------------------------------------------------
// Entities inside a device
// ---------------------------------------------------------------------------

/// Reset placement of one entity inside its device. Start with [`entity`].
#[derive(Clone, Copy, Default)]
pub struct EntitySpec {
    scope: Option<ResetScope>,
    per_instance: Option<ResetScopeKind>,
}

/// An entity whose registers reset with the scope they inherit.
pub const fn entity() -> EntitySpec {
    EntitySpec {
        scope: None,
        per_instance: None,
    }
}

impl EntitySpec {
    /// Registers without a scope of their own reset with `scope`.
    pub const fn reset_scope(mut self, scope: ResetScope) -> Self {
        self.scope = Some(scope);
        self.per_instance = None;
        self
    }

    /// Registers without a scope of their own reset with their repeat
    /// instance: VF `i` resets with `ResetScope::vf(i)`.
    pub const fn reset_per_instance(mut self, kind: ResetScopeKind) -> Self {
        self.per_instance = Some(kind);
        self.scope = None;
        self
    }
}

/// `parent.name`, or whichever of the two is not empty.
pub(crate) fn join_name(parent: &str, name: &str) -> String {
    if parent.is_empty() || name.is_empty() {
        return format!("{parent}{name}");
    }
    format!("{parent}.{name}")
}

/// Where an entity's registers belong: their name path below the map's name,
/// the reset scope they inherit and the repeat instance they are part of.
#[derive(Clone)]
pub struct RegScope {
    pub(crate) name: String,
    pub(crate) instance: Option<u32>,
    pub(crate) reset: Option<ResetScope>,
}

impl RegScope {
    /// The device itself.
    pub fn root() -> Self {
        Self {
            name: String::new(),
            instance: None,
            reset: None,
        }
    }

    /// Name path of the entity below the map's name; empty for the device.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The repeat instance the entity is part of.
    pub fn instance(&self) -> Option<u32> {
        self.instance
    }

    /// The entity `name` of this scope, placed as `spec` states.
    pub fn member(&self, name: &str, spec: EntitySpec) -> Result<Self, Error> {
        if spec.per_instance.is_some() {
            return Err(Error::configuration(
                "single entity cannot use per-instance reset scope",
            ));
        }
        let mut scope = self.clone();
        scope.name = join_name(&scope.name, name);
        scope.reset = spec.scope.or(self.reset);
        Ok(scope)
    }

    /// Instance `index` of the repeated entity `name`, placed as `spec` states.
    pub fn repeat_member(&self, name: &str, index: u32, spec: EntitySpec) -> Self {
        let reset = match spec.per_instance {
            Some(ResetScopeKind::Vf) => Some(ResetScope::vf(index)),
            Some(kind) => Some(ResetScope { kind, vf_id: 0 }),
            None => spec.scope.or(self.reset),
        };
        Self {
            name: format!("{}[{index}]", join_name(&self.name, name)),
            instance: Some(index),
            reset,
        }
    }
}

/// Name of the entity at `scope` inside a map named `map_name`.
#[doc(hidden)]
pub fn scope_name(map_name: &str, scope: &RegScope) -> String {
    join_name(map_name, &scope.name)
}

/// Instances `0..N` of a repeated entity: `scope(index)` places instance
/// `index`, and `build` creates it there.
#[doc(hidden)]
pub fn repeat<B, Ctx: 'static, const N: usize>(
    map: &mut RegisterMap<Ctx>,
    scope: impl Fn(u32) -> RegScope,
    build: fn(&mut RegisterMap<Ctx>, RegScope) -> Result<B, Error>,
) -> Result<[B; N], Error> {
    let mut instances = Vec::with_capacity(N);
    for index in 0..N as u32 {
        instances.push(build(map, scope(index))?);
    }
    match instances.try_into() {
        Ok(instances) => Ok(instances),
        Err(_) => unreachable!("a Vec of N items converts to an array of N"),
    }
}

/// Next register of the entity being built; `reg_entity!` emits one call
/// per field.
#[doc(hidden)]
#[inline]
pub fn next_node(nodes: &mut std::vec::IntoIter<EntityRef>) -> EntityRef {
    nodes.next().expect("one register per field")
}

/// Runs `fill` and returns what it collected; `reg_entity!` passes `out`.
#[doc(hidden)]
pub fn collect(fill: impl FnOnce(&mut Vec<EntityRef>)) -> Vec<EntityRef> {
    let mut registers = Vec::new();
    fill(&mut registers);
    registers
}

/// Region of an entity made of registers only: it is named after the entity
/// its first register belongs to.
#[doc(hidden)]
pub fn leaf_bundle(registers: Vec<EntityRef>) -> EntityBundleInfo {
    let name = match registers.first() {
        Some(register) => register.entity_name(),
        None => panic!("reg_entity! declares at least one register or one nested entity"),
    };
    EntityBundleInfo {
        base: 0,
        name,
        registers,
    }
}

// ---------------------------------------------------------------------------
// Macros
// ---------------------------------------------------------------------------

/// Declares one entity: its registers, each a [`RegView`](crate::RegView)
/// field, and its access groups.
///
/// A field is `name: Type = at(offset)...`, ended by `;`, `,` or nothing. The
/// register is as wide as `Type`, is named after the field and takes its
/// array shape from the descriptor. The entity gets `ENTITY`, a constant table
/// the engine reads through one non-generic call, and `build(map, scope)`.
///
/// Nested entities go in `entities { .. }` and `repeat_entities { .. }`
/// blocks; see [`reg_device!`](crate::reg_device).
#[macro_export]
macro_rules! reg_entity {
    ($(#[$meta:meta])* $vis:vis struct $name:ident<$ctx:ident $( : 'static )? $( = $default:ty )?> { $($body:tt)* } $(;)?) => {
        $crate::__reg_bundle!{
            @body $name $ctx entity self map scope nodes out [$($meta)*] [$vis] [$( = $default )?]
            [] [] [] [] [] [] [] [] [] [] {} $($body)*}
    };
}

/// Declares the registers of a device, its nested entities and its address
/// views. It expands to what [`reg_entity!`](crate::reg_entity) does, plus
/// `create(map)`: the registers, then the declared layout.
///
/// `layout |dev| { .. }` returns the [`AddressSpace`](crate::AddressSpace) of
/// the device; `dev` is the finished bundle, so views map its entities.
#[macro_export]
macro_rules! reg_device {
    ($(#[$meta:meta])* $vis:vis struct $name:ident<$ctx:ident $( : 'static )? $( = $default:ty )?> { $($body:tt)* } $(;)?) => {
        $crate::__reg_bundle!{
            @body $name $ctx device self map scope nodes out [$($meta)*] [$vis] [$( = $default )?]
            [] [] [] [] [] [] [] [] [] [] {} $($body)*}
    };
}

/// The parser and emitter behind `reg_entity!` and `reg_device!`.
///
/// `reg_entity!` passes the receiver and the names of the locals of `build`
/// down as tokens, so that every rule writes with one hygiene context.
#[doc(hidden)]
#[macro_export]
macro_rules! __reg_bundle {
    // ---- body ---------------------------------------------------------------
    // `$layout` is `{}` or `{ |dev { .. } }`. Accumulators are bracket groups.
    (@body $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt $gdefs:tt
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*]
        [$($gdescs:tt)*] [$($mfields:tt)*] [$($mbuild:tt)*] [$($mout:tt)*] [$($mreset:tt)*] $layout:tt
        access_groups { $($groups:tt)* } $($rest:tt)*) => {
        $crate::__reg_bundle!{@body $name $ctx $kind $this $map $scope $nodes $out $smeta $svis $gdefs
            [$($fields)*] [$($descs)*] [$($views)*] [$($refs)*] [$($reset)*]
            [$($gdescs)*] [$($mfields)*] [$($mbuild)*] [$($mout)*] [$($mreset)*] $layout
            groups { $($groups)* } $($rest)*}
    };
    (@body $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt $gdefs:tt
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*]
        [$($gdescs:tt)*] [$($mfields:tt)*] [$($mbuild:tt)*] [$($mout:tt)*] [$($mreset:tt)*] $layout:tt
        $(#[$attr:meta])* groups {
            $(
                $(#[$gmeta:meta])* $gvis:vis $group:ident $(: $gty:ty)? = {
                    members: [$($member_of:ident),* $(,)?] $(,)?
                    coordinates: [$( $call:ident ( $key:path $(, $dimension:literal)? ) ),* $(,)?] $(,)?
                    derive: [$( map_index($source:path, $output:path) $(. $method:ident ($($arg:tt)*))* ),*] $(,)?
                } $(;)? $(,)?
            )*
        } $($rest:tt)*) => {
        $crate::__reg_bundle!{@body $name $ctx $kind $this $map $scope $nodes $out $smeta $svis $gdefs
            [$($fields)*] [$($descs)*] [$($views)*] [$($refs)*] [$($reset)*]
            [$($gdescs)*
                $(
                    $crate::dsl::AccessGroupDesc {
                        name: stringify!($group),
                        members: &[$(stringify!($member_of)),*],
                        coordinates: &[$(
                            $crate::__reg_bundle!(@coord $call $key $(, $dimension)?)),*],
                        derive: &[$(
                            $crate::dsl::map_index($source, $output) $(. $method($($arg)*))*),*],
                    },
                )*
            ]
            [$($mfields)*] [$($mbuild)*] [$($mout)*] [$($mreset)*] $layout $($rest)*}
    };
    (@body $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt $gdefs:tt
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*]
        [$($gdescs:tt)*] [$($mfields:tt)*] [$($mbuild:tt)*] [$($mout:tt)*] [$($mreset:tt)*] $layout:tt
        $(#[$attr:meta])* entities {
            $(
                $(#[$mmeta:meta])* $mvis:vis $member:ident : $mty:ty
                    = entity ( ) $(. $method:ident ($($arg:tt)*))* $(;)? $(,)?
            )*
        } $($rest:tt)*) => {
        $crate::__reg_bundle!{@body $name $ctx $kind $this $map $scope $nodes $out $smeta $svis $gdefs
            [$($fields)*] [$($descs)*] [$($views)*] [$($refs)*] [$($reset)*] [$($gdescs)*]
            [$($mfields)* $( $(#[$mmeta])* $mvis $member: $mty, )*]
            [$($mbuild)*
                $( $member: <$mty>::build($map, $scope.member(
                    stringify!($member), $crate::dsl::entity() $(. $method($($arg)*))*)?)?, )*]
            [$($mout)* $( $crate::EntityBundle::registers_into(&$this.$member, $out); )*]
            [$($mreset)* $( $crate::EntityBundle::reset(&$this.$member); )*]
            $layout $($rest)*}
    };
    (@body $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt $gdefs:tt
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*]
        [$($gdescs:tt)*] [$($mfields:tt)*] [$($mbuild:tt)*] [$($mout:tt)*] [$($mreset:tt)*] $layout:tt
        $(#[$attr:meta])* repeat_entities {
            $(
                $(#[$mmeta:meta])* $mvis:vis $array:ident : [$ety:ty; $count:expr]
                    = entity ( ) $(. $method:ident ($($arg:tt)*))* $(;)? $(,)?
            )*
        } $($rest:tt)*) => {
        $crate::__reg_bundle!{@body $name $ctx $kind $this $map $scope $nodes $out $smeta $svis $gdefs
            [$($fields)*] [$($descs)*] [$($views)*] [$($refs)*] [$($reset)*] [$($gdescs)*]
            [$($mfields)* $( $(#[$mmeta])* $mvis $array: [$ety; $count], )*]
            [$($mbuild)*
                $( $array: $crate::dsl::repeat($map, |index| $scope.repeat_member(
                    stringify!($array), index, $crate::dsl::entity() $(. $method($($arg)*))*), <$ety>::build)?, )*]
            [$($mout)* $( for instance in &$this.$array {
                $crate::EntityBundle::registers_into(instance, $out); } )*]
            [$($mreset)* $( for instance in &$this.$array { $crate::EntityBundle::reset(instance); } )*]
            $layout $($rest)*}
    };
    (@body $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt $gdefs:tt
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*]
        [$($gdescs:tt)*] [$($mfields:tt)*] [$($mbuild:tt)*] [$($mout:tt)*] [$($mreset:tt)*] $layout:tt
        layout |$dev:ident| $body:tt $($rest:tt)*) => {
        $crate::__reg_bundle!{@layout_allowed $kind}
        $crate::__reg_bundle!{@body $name $ctx $kind $this $map $scope $nodes $out $smeta $svis $gdefs
            [$($fields)*] [$($descs)*] [$($views)*] [$($refs)*] [$($reset)*]
            [$($gdescs)*] [$($mfields)*] [$($mbuild)*] [$($mout)*] [$($mreset)*] { |$dev $body } $($rest)*}
    };
    (@body $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt $gdefs:tt
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*]
        [$($gdescs:tt)*] [$($mfields:tt)*] [$($mbuild:tt)*] [$($mout:tt)*] [$($mreset:tt)*] $layout:tt
        $(#[$m1:meta])* $v1:vis $f1:ident : $t1:ty = $d1:expr ;
        $(#[$m2:meta])* $v2:vis $f2:ident : $t2:ty = $d2:expr ;
        $(#[$m3:meta])* $v3:vis $f3:ident : $t3:ty = $d3:expr ;
        $(#[$m4:meta])* $v4:vis $f4:ident : $t4:ty = $d4:expr ; $($rest:tt)*) => {
        $crate::__reg_bundle!{@body $name $ctx $kind $this $map $scope $nodes $out $smeta $svis $gdefs
            [$($fields)*
                $(#[$m1])* $v1 $f1: $crate::RegView<$t1, $ctx, { ($d1).rank as usize }>,
                $(#[$m2])* $v2 $f2: $crate::RegView<$t2, $ctx, { ($d2).rank as usize }>,
                $(#[$m3])* $v3 $f3: $crate::RegView<$t3, $ctx, { ($d3).rank as usize }>,
                $(#[$m4])* $v4 $f4: $crate::RegView<$t4, $ctx, { ($d4).rank as usize }>,]
            [$($descs)*
                $crate::RegDesc { name: stringify!($f1), value_bits: <$t1 as $crate::RegisterValue>::BITS as u32, ..$crate::__reg_bundle!(@unwrap { $d1 }) },
                $crate::RegDesc { name: stringify!($f2), value_bits: <$t2 as $crate::RegisterValue>::BITS as u32, ..$crate::__reg_bundle!(@unwrap { $d2 }) },
                $crate::RegDesc { name: stringify!($f3), value_bits: <$t3 as $crate::RegisterValue>::BITS as u32, ..$crate::__reg_bundle!(@unwrap { $d3 }) },
                $crate::RegDesc { name: stringify!($f4), value_bits: <$t4 as $crate::RegisterValue>::BITS as u32, ..$crate::__reg_bundle!(@unwrap { $d4 }) },]
            [$($views)*
                $f1: <$crate::RegView<$t1, $ctx, { ($d1).rank as usize }>>::adopt($crate::dsl::next_node(&mut $nodes)),
                $f2: <$crate::RegView<$t2, $ctx, { ($d2).rank as usize }>>::adopt($crate::dsl::next_node(&mut $nodes)),
                $f3: <$crate::RegView<$t3, $ctx, { ($d3).rank as usize }>>::adopt($crate::dsl::next_node(&mut $nodes)),
                $f4: <$crate::RegView<$t4, $ctx, { ($d4).rank as usize }>>::adopt($crate::dsl::next_node(&mut $nodes)),]
            [$($refs)* $out.push($crate::EntityRef::new(&$this.$f1)); $out.push($crate::EntityRef::new(&$this.$f2));
                $out.push($crate::EntityRef::new(&$this.$f3)); $out.push($crate::EntityRef::new(&$this.$f4));]
            [$($reset)* $crate::EntityRef::new(&$this.$f1).reset(); $crate::EntityRef::new(&$this.$f2).reset();
                $crate::EntityRef::new(&$this.$f3).reset(); $crate::EntityRef::new(&$this.$f4).reset();]
            [$($gdescs)*] [$($mfields)*] [$($mbuild)*] [$($mout)*] [$($mreset)*] $layout $($rest)*}
    };
    (@body $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt $gdefs:tt
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*]
        [$($gdescs:tt)*] [$($mfields:tt)*] [$($mbuild:tt)*] [$($mout:tt)*] [$($mreset:tt)*] $layout:tt
        $(#[$fmeta:meta])* $fvis:vis $field:ident : $ty:ty = $desc:expr ; $($rest:tt)*) => {
        $crate::__reg_bundle!{@field $name $ctx $kind $this $map $scope $nodes $out $smeta $svis $gdefs
            [$($fields)*] [$($descs)*] [$($views)*] [$($refs)*] [$($reset)*]
            [$($gdescs)*] [$($mfields)*] [$($mbuild)*] [$($mout)*] [$($mreset)*] $layout
            [$($fmeta)*] $fvis $field $ty, { $desc } $($rest)*}
    };
    (@body $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt $gdefs:tt
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*]
        [$($gdescs:tt)*] [$($mfields:tt)*] [$($mbuild:tt)*] [$($mout:tt)*] [$($mreset:tt)*] $layout:tt
        $(#[$fmeta:meta])* $fvis:vis $field:ident : $ty:ty = $desc:expr , $($rest:tt)*) => {
        $crate::__reg_bundle!{@field $name $ctx $kind $this $map $scope $nodes $out $smeta $svis $gdefs
            [$($fields)*] [$($descs)*] [$($views)*] [$($refs)*] [$($reset)*]
            [$($gdescs)*] [$($mfields)*] [$($mbuild)*] [$($mout)*] [$($mreset)*] $layout
            [$($fmeta)*] $fvis $field $ty, { $desc } $($rest)*}
    };
    (@body $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt $gdefs:tt
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*]
        [$($gdescs:tt)*] [$($mfields:tt)*] [$($mbuild:tt)*] [$($mout:tt)*] [$($mreset:tt)*] $layout:tt
        $(#[$fmeta:meta])* $fvis:vis $field:ident : $ty:ty = $desc:expr) => {
        $crate::__reg_bundle!{@field $name $ctx $kind $this $map $scope $nodes $out $smeta $svis $gdefs
            [$($fields)*] [$($descs)*] [$($views)*] [$($refs)*] [$($reset)*]
            [$($gdescs)*] [$($mfields)*] [$($mbuild)*] [$($mout)*] [$($mreset)*] $layout
            [$($fmeta)*] $fvis $field $ty, { $desc }}
    };
    (@body $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt $gdefs:tt
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*]
        [$($gdescs:tt)*] [$($mfields:tt)*] [$($mbuild:tt)*] [$($mout:tt)*] [$($mreset:tt)*] $layout:tt) => {
        $crate::__reg_bundle!{@emit $name $ctx $kind $this $map $scope $nodes $out $smeta $svis $gdefs
            [$($mfields)*] [$($mbuild)*] [$($mout)*] [$($mreset)*]
            [$($fields)*] [$($descs)*] [$($views)*] [$($refs)*] [$($reset)*] [$($gdescs)*] $layout}
    };
    (@layout_allowed device) => {};
    (@layout_allowed entity) => {
        compile_error!("layout belongs in reg_device!: reg_entity! declares registers only");
    };

    // ---- one register: field, check, table, view, bundle ----------------------
    // `$desc` is the descriptor in braces, so it is usable as an expression.
    (@field $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt $gdefs:tt
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*]
        [$($gdescs:tt)*] [$($mfields:tt)*] [$($mbuild:tt)*] [$($mout:tt)*] [$($mreset:tt)*] $layout:tt
        [$($fmeta:meta)*] $fvis:vis $field:ident $ty:ty, $desc:tt $($rest:tt)*) => {
        $crate::__reg_bundle!{@body $name $ctx $kind $this $map $scope $nodes $out $smeta $svis $gdefs
            [$($fields)* $(#[$fmeta])* $fvis $field: $crate::RegView<$ty, $ctx, { ($desc).rank as usize }>,]
            [$($descs)* $crate::RegDesc {
                name: stringify!($field),
                value_bits: <$ty as $crate::RegisterValue>::BITS as u32,
                ..$crate::__reg_bundle!(@unwrap $desc)
            },]
            [$($views)* $field: <$crate::RegView<$ty, $ctx, { ($desc).rank as usize }>>::adopt(
                $crate::dsl::next_node(&mut $nodes)),]
            [$($refs)* $out.push($crate::EntityRef::new(&$this.$field));]
            [$($reset)* $crate::EntityRef::new(&$this.$field).reset();]
            [$($gdescs)*] [$($mfields)*] [$($mbuild)*] [$($mout)*] [$($mreset)*] $layout $($rest)*}
    };
    (@unwrap { $desc:expr }) => { $desc };

    // ---- one coordinate: `dim(KEY, N)` or `ident(KEY)` ------------------------
    (@coord dim $key:path, $dimension:literal) => { $crate::dsl::dim($key, $dimension) };
    (@coord ident $key:path) => { $crate::dsl::ident($key) };

    // ---- emit ---------------------------------------------------------------
    // A leaf holds registers only; an entity with nested entities also keeps
    // the name of its region.
    (@emit $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        $smeta:tt $svis:tt [$($default:tt)*]
        [] [] [] [] []
        [] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*] [$($gdescs:tt)*] $layout:tt) => {
        compile_error!("reg_entity! declares at least one register or one nested entity");
    };
    (@emit $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        [$($smeta:meta)*] [$svis:vis] [$($default:tt)*]
        [] [] [] []
        [$($fields:tt)+] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*] [$($gdescs:tt)*] $layout:tt) => {
        $(#[$smeta])*
        #[allow(non_snake_case)]
        $svis struct $name<$ctx: 'static $($default)*> {
            $($fields)*
        }
        impl<$ctx: 'static> $name<$ctx> {
            /// Registers and access groups of the entity, as the engine reads them.
            #[doc(hidden)]
            pub const ENTITY: $crate::dsl::EntityDesc = $crate::dsl::EntityDesc {
                registers: &[$($descs)*],
                groups: &[$($gdescs)*],
            };

            /// Creates the registers of the entity inside `map`, at `scope`.
            pub fn build(
                $map: &mut $crate::RegisterMap<$ctx>,
                $scope: $crate::dsl::RegScope,
            ) -> ::core::result::Result<Self, $crate::Error> {
                let mut $nodes = $map.instantiate_entity(&$scope, &Self::ENTITY)?.into_iter();
                Ok(Self { $($views)* })
            }
        }
        impl<$ctx: 'static> $crate::EntityBundle for $name<$ctx> {
            fn bundle($this: &$name<$ctx>) -> $crate::EntityBundleInfo {
                $crate::dsl::leaf_bundle($crate::dsl::collect(
                    |$out: &mut ::std::vec::Vec<$crate::EntityRef>| { $($refs)* }))
            }
            fn registers_into($this: &$name<$ctx>, $out: &mut ::std::vec::Vec<$crate::EntityRef>) {
                $($refs)*
            }
            fn reset($this: &$name<$ctx>) {
                $($reset)*
            }
        }
        $crate::__reg_bundle!(@layout $name $ctx $kind $map $layout);
    };
    (@emit $name:ident $ctx:ident $kind:ident $this:ident $map:ident $scope:ident $nodes:ident $out:ident
        [$($smeta:meta)*] [$svis:vis] [$($default:tt)*]
        [$($mfields:tt)*] [$($mbuild:tt)+] [$($mout:tt)*] [$($mreset:tt)*]
        [$($fields:tt)*] [$($descs:tt)*] [$($views:tt)*] [$($refs:tt)*] [$($reset:tt)*] [$($gdescs:tt)*] $layout:tt) => {
        $(#[$smeta])*
        #[allow(non_snake_case)]
        $svis struct $name<$ctx: 'static $($default)*> {
            name: ::std::string::String,
            $($fields)*
            $($mfields)*
        }
        impl<$ctx: 'static> $name<$ctx> {
            /// Registers and access groups of the entity, as the engine reads them.
            #[doc(hidden)]
            pub const ENTITY: $crate::dsl::EntityDesc = $crate::dsl::EntityDesc {
                registers: &[$($descs)*],
                groups: &[$($gdescs)*],
            };

            /// Creates the registers and nested entities inside `map`, at `scope`.
            pub fn build(
                $map: &mut $crate::RegisterMap<$ctx>,
                $scope: $crate::dsl::RegScope,
            ) -> ::core::result::Result<Self, $crate::Error> {
                let name = $crate::dsl::scope_name($map.name(), &$scope);
                let mut $nodes = $map.instantiate_entity(&$scope, &Self::ENTITY)?.into_iter();
                Ok(Self {
                    name,
                    $($views)*
                    $($mbuild)*
                })
            }
        }
        impl<$ctx: 'static> $crate::EntityBundle for $name<$ctx> {
            fn bundle($this: &$name<$ctx>) -> $crate::EntityBundleInfo {
                $crate::EntityBundleInfo {
                    base: 0,
                    name: $this.name.clone(),
                    registers: $crate::dsl::collect(
                        |$out: &mut ::std::vec::Vec<$crate::EntityRef>| { $($refs)* $($mout)* }),
                }
            }
            fn registers_into($this: &$name<$ctx>, $out: &mut ::std::vec::Vec<$crate::EntityRef>) {
                $($refs)*
                $($mout)*
            }
            fn reset($this: &$name<$ctx>) {
                $($reset)*
                $($mreset)*
            }
        }
        $crate::__reg_bundle!(@layout $name $ctx $kind $map $layout);
    };

    // ---- declared layout of a device ----------------------------------------
    (@layout $name:ident $ctx:ident $kind:tt $map:ident {}) => {};
    (@layout $name:ident $ctx:ident $kind:tt $map:ident { |$dev:ident $body:tt }) => {
        impl<$ctx: 'static> $name<$ctx> {
            /// Address views of the device.
            pub fn layout($dev: &$name<$ctx>) -> $crate::AddressSpace $body

            /// Creates the device inside `map`: its registers, then its
            /// declared layout.
            pub fn create($map: &mut $crate::RegisterMap<$ctx>) -> ::core::result::Result<Self, $crate::Error> {
                let regs = Self::build($map, $crate::dsl::RegScope::root())?;
                $map.apply_declared_layout(&Self::layout(&regs))?;
                Ok(regs)
            }
        }
    };
}

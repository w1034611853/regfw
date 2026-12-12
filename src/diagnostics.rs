//! Diagnostics (C++ `src/diagnostics/`): layout reports, address explanations,
//! register dumps and their log emission. Nothing here runs on the MMIO path,
//! and no report executes a resolver or a callback.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::ptr;
use std::rc::Rc;

use crate::decoder::{entity, AliasEntry};
use crate::entity::{NodePtr, RegView};
use crate::map_core::RegisterMap;
use crate::map_core::{hlog_hexdump_ex, hlog_write, LayoutScope, MapCore, LOG_DEBUG, LOG_TRACE, LOG_WARN};
use crate::types::*;

// ---------------------------------------------------------------------------
// Layout report
// ---------------------------------------------------------------------------

/// One repeated axis above a window, outermost first.
struct Axis {
    symbol: String,
    count: u64,
    stride: u64,
    index: u64,
}

fn axes(scopes: &[LayoutScope], id: usize) -> Vec<Axis> {
    let mut out = Vec::new();
    let mut current = id;
    loop {
        let scope = &scopes[current];
        if let Some((count, stride, index)) = scope.repeat.filter(|repeat| repeat.0 > 1) {
            out.push(Axis {
                symbol: String::new(),
                count,
                stride,
                index,
            });
        }
        match scope.parent {
            Some(parent) => current = parent,
            None => break,
        }
    }
    out.reverse();
    for (position, axis) in out.iter_mut().enumerate() {
        axis.symbol = match position {
            0 => "i".to_owned(),
            1 => "j".to_owned(),
            2 => "k".to_owned(),
            other => format!("n{other}"),
        };
    }
    out
}

/// False for the copies of a repeated family other than the first.
fn visible(scopes: &[LayoutScope], id: usize) -> bool {
    let mut current = id;
    loop {
        let scope = &scopes[current];
        if scope.repeat.is_some_and(|(_, _, index)| index != 0) {
            return false;
        }
        match scope.parent {
            Some(parent) => current = parent,
            None => return true,
        }
    }
}

/// Replaces the `[index]` of every repeated scope in `name` by its axis symbol.
fn symbolic(scopes: &[LayoutScope], name: &str) -> String {
    let mut edits = Vec::new();
    for (id, scope) in scopes.iter().enumerate() {
        let Some((_, _, index)) = scope.repeat.filter(|repeat| repeat.0 > 1) else {
            continue;
        };
        let suffix = format!("[{index}]");
        if !scope.name.ends_with(&suffix) || !name.starts_with(&scope.name) {
            continue;
        }
        if name.as_bytes().get(scope.name.len()).is_some_and(|next| *next != b'.' && *next != b'+') {
            continue;
        }
        let symbol = axes(scopes, id).last().expect("a repeated scope has an axis").symbol.clone();
        edits.push((scope.name.len() - suffix.len(), scope.name.len(), format!("[{symbol}]")));
    }
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.0));
    let mut out = name.to_owned();
    for (start, end, replacement) in edits {
        out.replace_range(start..end, &replacement);
    }
    out
}

fn combinations(axes: &[Axis]) -> u64 {
    axes.iter()
        .try_fold(1u64, |count, axis| count.checked_mul(axis.count))
        .unwrap_or(0)
}

fn domains(axes: &[Axis]) -> String {
    axes.iter()
        .map(|axis| format!("{}=0..{}", axis.symbol, axis.count - 1))
        .collect::<Vec<_>>()
        .join(", ")
}

fn hex(value: u64) -> String {
    format!("0x{value:08x}")
}

/// Range of the representative instance, then `+ axis*stride` per axis.
fn formula(mut base: u64, size: u64, axes: &[Axis]) -> String {
    for axis in axes {
        base -= axis.index * axis.stride;
    }
    let mut out = format!("{}..{}", hex(base), hex(base + size - 1));
    for axis in axes {
        out.push_str(&format!(" + {}*{}", axis.symbol, hex(axis.stride)));
    }
    out
}

fn reset_name(kind: ResetScopeKind) -> &'static str {
    match kind {
        ResetScopeKind::Global => "GLOBAL",
        ResetScopeKind::Pf => "PF",
        ResetScopeKind::Vf => "VF",
    }
}

fn policy_name(policy: AliasAccessPolicy) -> String {
    fn part(allowed: bool, action: DeniedAccessAction, name: &str) -> String {
        match (allowed, action) {
            (true, _) => name.to_owned(),
            (false, DeniedAccessAction::Ignore) => format!("{name}:ignore"),
            (false, DeniedAccessAction::Error) => format!("{name}:error"),
        }
    }
    format!(
        "{}, {}",
        part(policy.allow_read, policy.denied_read, "R"),
        part(policy.allow_write, policy.denied_write, "W")
    )
}

/// `[a,b]`, in decimal or hex.
fn list<T: fmt::Display + fmt::LowerHex>(values: &[T], hexadecimal: bool) -> String {
    let items: Vec<String> = values
        .iter()
        .map(|value| {
            if hexadecimal {
                format!("0x{value:x}")
            } else {
                value.to_string()
            }
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn columns(text: &str) -> usize {
    text.chars().count()
}

/// Box-drawing table with one width per column; an empty table prints `(none)`.
#[cold]
fn table(out: &mut String, title: &str, header: &[&str], rows: Vec<Vec<String>>) {
    if rows.is_empty() {
        let _ = fmt::Write::write_fmt(out, format_args!("\n{title}: (none)\n"));
        return;
    }
    let rows: Vec<Vec<String>> = rows
        .into_iter()
        .map(|row| {
            row.iter()
                .map(|value| value.replace('\n', "\\n").replace(['\r', '\t'], " "))
                .collect()
        })
        .collect();
    let mut widths: Vec<usize> = header.iter().map(|title| columns(title)).collect();
    for row in &rows {
        for (width, value) in widths.iter_mut().zip(row) {
            *width = (*width).max(columns(value));
        }
    }
    let border = |out: &mut String, left: &str, joint: &str, right: &str| {
        out.push_str(left);
        for (position, width) in widths.iter().enumerate() {
            out.extend(std::iter::repeat_n('─', width + 2));
            out.push_str(if position + 1 == widths.len() { right } else { joint });
        }
        out.push('\n');
    };
    let emit = |out: &mut String, row: &[String]| {
        out.push('│');
        for (width, value) in widths.iter().zip(row) {
            let _ = fmt::Write::write_fmt(out, format_args!(" {value}{} │", " ".repeat(width - columns(value))));
        }
        out.push('\n');
    };
    let _ = fmt::Write::write_fmt(out, format_args!("\n{title}\n"));
    border(out, "┌", "┬", "┐");
    emit(out, &header.iter().map(|title| title.to_string()).collect::<Vec<_>>());
    border(out, "├", "┼", "┤");
    for row in &rows {
        emit(out, row);
    }
    border(out, "└", "┴", "┘");
}

/// Warnings of the layout: the validator's, and the identity-domain lint. A
/// rule conditioned on a domain no view declares always falls back.
pub(crate) fn layout_warnings(core: &MapCore) -> Vec<LayoutWarning> {
    let mut out = core.warnings.clone();
    let mut seen: HashSet<(Rc<str>, u32)> = HashSet::new();
    for node in core.entities() {
        for group in &node.derivations {
            for rule in &group.plan.derivations {
                let Some(domain) = rule.condition_domain else {
                    continue;
                };
                if core.identities.iter().any(|window| window.domain == domain)
                    || !seen.insert((Rc::clone(&group.name), domain))
                {
                    continue;
                }
                out.push(LayoutWarning {
                    code: "REGFW_MISSING_IDENTITY_DOMAIN",
                    subject: group.name.to_string(),
                    message: format!(
                        "identity_domain({domain}) has no declared identity window; conditional mapping always falls back"
                    ),
                });
            }
        }
    }
    out
}

/// The words one view selects of one register.
struct Selection {
    node: NodePtr,
    scope: u32,
    /// Bus address of the register's origin inside the view.
    origin: i128,
    low: u64,
    high: u64,
    words: usize,
    /// Words selected per element.
    elements: BTreeMap<usize, usize>,
    /// Lanes selected per element.
    lanes: BTreeMap<usize, u64>,
    priority: i32,
    policy: AliasAccessPolicy,
}

/// Runs of consecutive elements, eight at most.
fn selection_text(elements: &BTreeMap<usize, usize>) -> String {
    let keys: Vec<usize> = elements.keys().copied().collect();
    let (mut text, mut runs, mut omitted, mut at) = (String::new(), 0, 0, 0);
    while at < keys.len() {
        let first = keys[at];
        let mut end = at + 1;
        while end < keys.len() && keys[end] == keys[end - 1] + 1 {
            end += 1;
        }
        let last = keys[end - 1];
        if runs >= 8 {
            omitted += 1;
        } else {
            if runs > 0 {
                text.push(',');
            }
            let _ = fmt::Write::write_fmt(&mut text, format_args!("{first}"));
            if first != last {
                let _ = fmt::Write::write_fmt(&mut text, format_args!("..{last}"));
            }
        }
        runs += 1;
        at = end;
    }
    if omitted > 0 {
        let _ = fmt::Write::write_fmt(&mut text, format_args!("; +{omitted} more runs"));
    }
    text
}

fn same_selection(a: &Selection, b: &Selection) -> bool {
    let (x, y) = (entity(a.node), entity(b.node));
    a.lanes == b.lanes
        && x.dims == y.dims
        && x.layout.strides == y.layout.strides
        && x.value_bytes == y.value_bytes
        && a.priority == b.priority
        && a.policy == b.policy
}

/// Rows of the register map: grouped by view, register and origin, with a
/// repeated family folded into one row when every copy selects the same words.
fn visible_rows(core: &MapCore, scopes: &[LayoutScope]) -> Vec<Vec<String>> {
    let Some(decoder) = &core.formula else {
        return Vec::new();
    };
    let mut groups: Vec<Selection> = Vec::new();
    for (address, _) in decoder.words() {
        // The element is absolute inside the register, also for a mapped slice.
        let mut alias = AliasEntry::hole(address);
        if decoder.decode(address, &mut alias).is_none() {
            continue;
        }
        let (linear, byte) = (alias.entry.linear as usize, alias.entry.byte_offset);
        let node = entity(alias.entry.node);
        let origin = i128::from(address) - i128::from(node.layout.local_addresses[linear]) - i128::from(byte);
        let position = groups.iter().position(|group| {
            group.scope == alias.scope && ptr::eq(group.node, alias.entry.node) && group.origin == origin
        });
        let group = match position {
            Some(position) => &mut groups[position],
            None => {
                groups.push(Selection {
                    node: alias.entry.node,
                    scope: alias.scope,
                    origin,
                    low: address,
                    high: address + 4,
                    words: 0,
                    elements: BTreeMap::new(),
                    lanes: BTreeMap::new(),
                    priority: alias.priority,
                    policy: alias.policy,
                });
                groups.last_mut().expect("just pushed")
            }
        };
        group.low = group.low.min(address);
        group.high = group.high.max(address + 4);
        group.words += 1;
        *group.elements.entry(linear).or_default() += 1;
        *group.lanes.entry(linear).or_default() |= 1 << (byte / 4);
    }
    let mut families: BTreeMap<(String, String, i128), Vec<usize>> = BTreeMap::new();
    for (index, group) in groups.iter().enumerate() {
        let node = entity(group.node);
        let view = decoder.scopes[group.scope as usize].name.to_string();
        let mut origin = group.origin;
        for axis in axes(scopes, group.scope as usize) {
            origin -= i128::from(axis.index * axis.stride);
        }
        let register = node
            .name
            .rsplit_once('.')
            .map_or(node.name.as_str(), |(_, register)| register);
        families
            .entry((symbolic(scopes, &view), register.to_owned(), origin))
            .or_default()
            .push(index);
    }
    let mut ordered: Vec<(u64, Vec<String>)> = Vec::new();
    for members in families.values() {
        let first = &groups[members[0]];
        let axes = axes(scopes, first.scope as usize);
        let compact = !axes.is_empty()
            && members.len() as u64 == combinations(&axes)
            && members.iter().all(|&member| same_selection(&groups[member], first));
        for &index in &members[..if compact { 1 } else { members.len() }] {
            let (group, node) = (&groups[index], entity(groups[index].node));
            let view = decoder.scopes[group.scope as usize].name.to_string();
            let base = group.origin + i128::from(node.layout.local_addresses[0]);
            let mut address = u64::try_from(base).map(hex).unwrap_or_else(|_| base.to_string());
            for (dimension, stride) in node.layout.strides.iter().enumerate() {
                address.push_str(&format!(" + x{dimension}*{}", hex(*stride)));
            }
            let mut shape = format!("{}-bit", node.value_bits);
            if node.rank > 0 {
                shape.push_str(&format!(
                    "; dims={}; strides={}",
                    list(&node.dims[..node.rank as usize], false),
                    list(&node.layout.strides, true)
                ));
            }
            let mut selected = format!(
                "elements={}/{}; linear={{{}}}; visible words={}",
                group.elements.len(),
                node.count,
                selection_text(&group.elements),
                group.words
            );
            let native_words = node.value_bytes.div_ceil(4).max(1) as usize;
            let partial = group.elements.values().filter(|&&words| words != native_words).count();
            if partial > 0 {
                selected.push_str(&format!("; partial elements={partial} (use explain_address for lanes)"));
            }
            if compact {
                for axis in &axes {
                    address.push_str(&format!(" + {}*{}", axis.symbol, hex(axis.stride)));
                }
                selected.push_str(&format!("; {}", domains(&axes)));
            }
            ordered.push((
                group.low,
                vec![
                    if compact { symbolic(scopes, &view) } else { view },
                    node.name.clone(),
                    address,
                    shape,
                    selected,
                    group.priority.to_string(),
                    policy_name(group.policy),
                ],
            ));
        }
    }
    // Presentation order is the numeric bus address.
    ordered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ordered.into_iter().map(|(_, columns)| columns).collect()
}

/// One table row per visible window: what it is for and which storage it reaches.
#[cold]
fn regions(core: &MapCore) -> Vec<Vec<String>> {
    let scopes = &core.layout_scopes;
    let mut regions = Vec::new();
    for (id, scope) in scopes.iter().enumerate() {
        if !visible(scopes, id) {
            continue;
        }
        let axes = axes(scopes, id);
        let mut purpose = if scope.reserved {
            "RESERVED".to_owned()
        } else {
            "VIEW".to_owned()
        };
        match &scope.target {
            Some((target, reset)) => {
                purpose = format!(
                    "VIEW → entity: {target}; priority={}; reset={}",
                    scope.priority,
                    reset_name(*reset)
                );
            }
            None => purpose.push_str(&format!("; priority={}", scope.priority)),
        }
        if !axes.is_empty() {
            purpose.push_str(&format!("; {}", domains(&axes)));
        }
        regions.push(vec![
            symbolic(scopes, &scope.name),
            formula(scope.base, scope.size, &axes),
            purpose,
        ]);
    }
    regions
}

/// `describe_layout(LayoutDetail::Summary)`: the window table, then the warnings.
pub(crate) fn describe_layout(core: &MapCore, detail: LayoutDetail) -> String {
    let mut out = String::from(
        "COMPOSED ENTITY / VIEW LAYOUT (static; resolvers are not executed)\n\
         Rows describe address views; entity: names referenced storage, not a new allocation. \
         Ranges are mapping bounds, not occupied register spans.\n\
         Folded repeats show the entity target/reset of the representative i=j=k=0 instance; \
         a shared entity keeps the same target name across entrances.\n",
    );
    table(
        &mut out,
        "BUNDLE / ADDRESS LAYOUT",
        &["Address view", "Address range / formula", "Purpose / storage target"],
        regions(core),
    );
    if detail == LayoutDetail::Full {
        table(
            &mut out,
            "VISIBLE REGISTER MAP (compact arrays)",
            &[
                "Selected view",
                "Register entity",
                "Element address formula",
                "Shape",
                "Visible selection",
                "Priority",
                "Access",
            ],
            visible_rows(core, &core.layout_scopes),
        );
        out.push_str(
            "x0..xN are register coordinates (0 <= xd < dims[d]); add a byte lane within the register. \
             Formulas describe declared geometry, not continuous coverage; visible selection excludes \
             shadowed elements/words. Repeats with identical visible selections show one representative \
             per family; exceptions stay explicit.\n",
        );
        let mut hooks: Vec<Vec<String>> = Vec::new();
        let mut seen = HashSet::new();
        for chain in &core.pre_chains {
            for (slot, view) in &chain.steps {
                if !seen.insert((*slot, Rc::clone(view))) {
                    continue;
                }
                let hook = &core.pre_slots[*slot as usize];
                let state = if hook.callback.is_some() {
                    "bound"
                } else if hook.deferred {
                    "deferred"
                } else {
                    "unbound"
                };
                hooks.push(vec![view.to_string(), hook.name.to_owned(), state.to_owned()]);
            }
        }
        if !hooks.is_empty() {
            table(&mut out, "VIEW PRE_ACCESS BINDINGS", &["View", "Key", "State"], hooks);
        }
    }
    let warnings: Vec<Vec<String>> = layout_warnings(core)
        .iter()
        .map(|warning| {
            vec![
                warning.code.to_owned(),
                warning.subject.clone(),
                warning.message.clone(),
            ]
        })
        .collect();
    if !warnings.is_empty() {
        table(&mut out, "LAYOUT WARNINGS", &["Code", "Entity", "Details"], warnings);
    }
    out
}

/// Writes the warnings and the layout once a map is finished: warnings at
/// `Warn`, the summary at `Debug`, the full report at `Trace`.
#[cold]
#[inline(never)]
pub(crate) fn emit_finish_logs(core: &MapCore) {
    if !core.log_enabled(LOG_WARN) {
        return;
    }
    for warning in layout_warnings(core) {
        core.emit(
            LOG_WARN,
            "Layout",
            &core.name_prefix,
            None,
            0,
            "",
            &format!("{} {}: {}", warning.code, warning.subject, warning.message),
        );
    }
    for (level, detail) in [(LOG_DEBUG, LayoutDetail::Summary), (LOG_TRACE, LayoutDetail::Full)] {
        if !core.log_enabled(level) {
            continue;
        }
        for line in describe_layout(core, detail).lines() {
            core.emit(
                level,
                "Layout",
                &core.name_prefix,
                None,
                0,
                "",
                if line.is_empty() { " " } else { line },
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Address explanation
// ---------------------------------------------------------------------------

fn scope_name<'a>(core: &'a MapCore, scope: u32) -> &'a str {
    core.formula
        .as_ref()
        .and_then(|decoder| decoder.scopes.get(scope as usize))
        .map_or("", |scope| scope.name.as_ref())
}

/// Decodes `from` and notes the step; the entry describes the selected word.
fn trace(core: &MapCore, from: u64, size: u8, out: &mut String) -> Result<AliasEntry, String> {
    let mut alias = AliasEntry::hole(from);
    core.resolve_static(from, size, &mut alias)
        .map_err(|failure| failure.message.to_owned())?;
    let _ = fmt::Write::write_fmt(
        out,
        format_args!(
            "  -> VIEW {} priority={}: {} -> {}\n",
            scope_name(core, alias.scope),
            alias.priority,
            hex(from),
            hex(alias.target)
        ),
    );
    Ok(alias)
}

/// Explains one bus access from the layout alone. `resolved_identity` is an
/// assumption to follow; no resolver or callback runs.
fn explain_rest(
    core: &MapCore,
    address: u64,
    size: u8,
    kind: RegTransactionKind,
    resolved_identity: Option<u32>,
    out: &mut String,
) -> Result<(), String> {
    if crate::access::size_bit(size) == 0 || address & (u64::from(size) - 1) != 0 {
        return Err("invalid/unaligned access".to_owned());
    }
    if address >= core.size || u64::from(size) > core.size - address {
        return Err("address outside map".to_owned());
    }
    let mut alias = trace(core, address, size, out)?;
    let mut unresolved_identity = false;
    // Only the request branch is known until an identity resolves.
    let identity = alias
        .identity
        .and_then(|index| core.identities.get(index as usize))
        .and_then(|window| {
            window
                .matches(address, u64::from(size), alias.instance)
                .map(|matched| (window, matched))
        });
    if let Some((window, (request, inner))) = identity {
        let (key, bound) = match window.resolver {
            Some(slot) => (
                core.identity_slots[slot as usize].name,
                core.identity_slots[slot as usize].callback.is_some(),
            ),
            None => ("global identity", core.identity_resolver.is_some()),
        };
        let _ = fmt::Write::write_fmt(
            out,
            format_args!(
                "  -> IDENTITY {} domain={} request_id={request} resolver={key} ({})\n",
                window.name,
                window.domain,
                if bound { "bound" } else { "unbound" }
            ),
        );
        match resolved_identity {
            Some(identity) => {
                if identity >= window.count {
                    return Err("supplied resolved identity out of range".to_owned());
                }
                let _ = fmt::Write::write_fmt(
                    out,
                    format_args!("     resolved_id={identity} (supplied assumption; resolver not executed)\n"),
                );
                if window.mode == IdentityRemapMode::RedirectBank {
                    // From here on the report names the resolved branch.
                    let target = trace(
                        core,
                        window.base + u64::from(identity) * window.stride + inner,
                        size,
                        out,
                    )?;
                    alias.policy = alias.policy.intersect(target.policy);
                    (alias.scope, alias.priority, alias.target, alias.entry, alias.pre_access) = (
                        target.scope,
                        target.priority,
                        target.target,
                        target.entry,
                        target.pre_access,
                    );
                }
            }
            None => {
                unresolved_identity = true;
                let _ = fmt::Write::write_fmt(out, format_args!("     resolved_id=? in [0,{}]\n", window.count - 1));
                if window.mode == IdentityRemapMode::RedirectBank {
                    let _ = fmt::Write::write_fmt(
                        out,
                        format_args!(
                            "     address formula: {} + resolved_id * {} + {} -> aliases -> register\n\
                             following target is the REQUEST BRANCH ONLY, not a resolved destination\n",
                            hex(window.base),
                            hex(window.stride),
                            hex(inner)
                        ),
                    );
                }
            }
        }
    } else {
        out.push_str("  -> IDENTITY none\n");
    }
    if let Some(chain) = alias.pre_access.map(|chain| &core.pre_chains[chain as usize]) {
        for (slot, view) in &chain.steps {
            let hook = &core.pre_slots[*slot as usize];
            let _ = fmt::Write::write_fmt(
                out,
                format_args!(
                    "  -> VIEW PRE_ACCESS {view} key={} ({})\n",
                    hook.name,
                    if hook.callback.is_some() { "bound" } else { "unbound" }
                ),
            );
        }
    }
    let allowed = if kind == RegTransactionKind::Write {
        alias.policy.allow_write
    } else {
        alias.policy.allow_read
    };
    let _ = fmt::Write::write_fmt(
        out,
        format_args!("  -> WINDOW ACCESS {}\n", if allowed { "allowed" } else { "denied" }),
    );
    if !allowed {
        let ignored = if kind == RegTransactionKind::Write {
            alias.policy.denied_write
        } else {
            alias.policy.denied_read
        } == DeniedAccessAction::Ignore;
        let _ = fmt::Write::write_fmt(
            out,
            format_args!(
                "     result={}; index and device callbacks skipped\n",
                if ignored { "Ignored" } else { "AccessError" }
            ),
        );
    }
    if alias.is_hole() {
        return Err("unmapped entity view address".to_owned());
    }
    let node = entity(alias.entry.node);
    let linear = alias.entry.linear as usize;
    let offset = alias.entry.byte_offset + (alias.target & 3) as u32;
    crate::access::validate_geometry(node.widths, node.value_bytes, offset, size)
        .map_err(|failure| failure.message.to_owned())?;
    let element = node.element_name(alias.entry.linear);
    let register = element.rsplit('.').next().unwrap_or(element.as_str());
    let _ = fmt::Write::write_fmt(
        out,
        format_args!(
            "  -> REGISTER {}.{} width={} bits byte_offset={offset}\n     entity={} request_element={linear}\n",
            scope_name(core, alias.scope),
            register,
            node.value_bits,
            node.name
        ),
    );
    let read_only = kind == RegTransactionKind::Write && node.plain_ro();
    if read_only {
        out.push_str("     read-only write: Ignored; index, pre_access, transaction staging and on_write skipped\n");
    }
    let mut remapped = false;
    for group in &node.derivations {
        for rule in &group.plan.derivations {
            let dimension = group
                .plan
                .coordinates
                .iter()
                .find(|coordinate| coordinate.key.id == rule.source.id);
            let _ = fmt::Write::write_fmt(
                out,
                format_args!(
                    "  -> INDEX {}: {}=index[{}] -> {}",
                    group.name,
                    rule.source.name,
                    dimension.map_or(0, |c| c.dimension),
                    rule.output.name
                ),
            );
            match rule.condition_domain {
                Some(domain) => {
                    let _ = fmt::Write::write_fmt(out, format_args!(" when identity_domain({domain})"));
                }
                None if rule.condition.is_some() => out.push_str(" when user predicate"),
                None => {}
            }
            if let Some(fallback) = rule.fallback {
                let _ = fmt::Write::write_fmt(out, format_args!(" otherwise {}", fallback.name));
            }
            let resolver = rule.resolver_name.unwrap_or("inline resolver");
            let _ = fmt::Write::write_fmt(
                out,
                format_args!(
                    " via {resolver} (not executed{})\n",
                    if rule.metadata_only { ", metadata only" } else { "" }
                ),
            );
            remapped |= !rule.metadata_only;
        }
    }
    if size == 8 && alias.target % 8 != 0 {
        return Err("invalid 64-bit access pair".to_owned());
    }
    if kind == RegTransactionKind::Read {
        let mode = node.transaction_policy.read;
        let high = matches!(mode, ReadMode::HighToLow | ReadMode::LatchLowOnHighRead);
        let first = if high {
            node.value_bytes.checked_sub(u32::from(size)).ok_or_else(|| "access exceeds register value".to_owned())?
        } else {
            0
        };
        match mode {
            ReadMode::LowToHigh | ReadMode::HighToLow => {
                let _ = fmt::Write::write_fmt(out, format_args!(
                    "  -> TRANSACTION first beat byte_offset={first} size={size}; continuation needs an active snapshot\n"
                ));
            }
            ReadMode::LatchHighOnLowRead | ReadMode::LatchLowOnHighRead => {
                let _ = fmt::Write::write_fmt(out, format_args!(
                    "  -> TRANSACTION first beat byte_offset={first} size={size}; neighboring window is latched for the next beat\n"
                ));
            }
            ReadMode::NativeOnly => out.push_str("  -> TRANSACTION native aligned beats only\n"),
            ReadMode::Independent => {}
        }
    }
    // A register of native beats only refuses this access unless it is one.
    let native = if kind == RegTransactionKind::Read {
        node.transaction_policy.read == ReadMode::NativeOnly
    } else {
        node.transaction_policy.write == WriteMode::NativeOnly
    };
    if native && !crate::wide_access::native_beat(offset, u32::from(size), node.value_bytes) {
        return Err("register accepts native aligned beats only".to_owned());
    }
    let element = if remapped && allowed && !read_only {
        "? (index resolver result required)".to_owned()
    } else {
        linear.to_string()
    };
    let _ = fmt::Write::write_fmt(
        out,
        format_args!(
            "  -> DESTINATION {} element={element}{}\n",
            node.name,
            if unresolved_identity {
                "; identity result also unresolved"
            } else {
                ""
            }
        ),
    );
    Ok(())
}

/// Explains an access from the layout alone.
pub(crate) fn explain(
    core: &MapCore,
    address: u64,
    size: u8,
    kind: RegTransactionKind,
    resolved_identity: Option<u32>,
) -> String {
    let mut out = String::new();
    let _ = fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "ADDRESS EXPLANATION (static; user callbacks are not executed)\nBUS {} {} size={size} bytes\n",
            if kind == RegTransactionKind::Write {
                "write"
            } else {
                "read"
            },
            hex(address)
        ),
    );
    if let Err(message) = explain_rest(core, address, size, kind, resolved_identity, &mut out) {
        let _ = fmt::Write::write_fmt(&mut out, format_args!("  -> STOP: {message}\n"));
    }
    out
}

// ---------------------------------------------------------------------------
// Register dumps
// ---------------------------------------------------------------------------

/// Value of one bitfield of a dumped register.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegDumpFieldValue {
    Unsigned {
        value: u64,
        width_bits: u8,
    },
    /// Every limb of a field wider than 64 bits, least significant first.
    Wide(Box<[RegData]>),
    Debug(String),
}

impl RegDumpFieldValue {
    #[inline]
    pub const fn unsigned(value: u64, width_bits: u8) -> Self {
        Self::Unsigned { value, width_bits }
    }

    /// A one-bit field.
    #[inline]
    pub const fn boolean(value: bool) -> Self {
        Self::Unsigned {
            value: value as u64,
            width_bits: 1,
        }
    }

    /// Text of a field that is not an unsigned integer.
    #[inline]
    pub fn debug(value: impl Into<String>) -> Self {
        Self::Debug(value.into())
    }
}

impl fmt::Display for RegDumpFieldValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // 0 and 1 read as flags; every other integer is hex.
            Self::Unsigned { value, .. } if *value <= 1 => write!(f, "{value}"),
            Self::Unsigned { value, .. } => write!(f, "{value:#x}"),
            Self::Wide(words) => {
                let top = words.last().expect("a wide field has limbs");
                write!(f, "{top:#x}")?;
                for word in words[..words.len() - 1].iter().rev() {
                    write!(f, "{word:016x}")?;
                }
                Ok(())
            }
            Self::Debug(value) => f.write_str(value),
        }
    }
}

/// One bitfield of a dumped register.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegDumpField {
    pub name: &'static str,
    pub value: RegDumpFieldValue,
}

impl RegDumpField {
    #[inline]
    pub const fn unsigned(name: &'static str, value: u64, width_bits: u8) -> Self {
        Self {
            name,
            value: RegDumpFieldValue::Unsigned { value, width_bits },
        }
    }

    /// A one-bit field.
    #[inline]
    pub const fn boolean(name: &'static str, value: bool) -> Self {
        Self {
            name,
            value: RegDumpFieldValue::Unsigned {
                value: value as u64,
                width_bits: 1,
            },
        }
    }

    /// A field that is not an unsigned integer, as text.
    #[inline]
    pub fn debug(name: &'static str, value: impl Into<String>) -> Self {
        Self {
            name,
            value: RegDumpFieldValue::Debug(value.into()),
        }
    }
}

/// Bitfields of a register value, for [`RegDump`]. Native integers and wide
/// values have none. A value with a constant
/// [`RegDumpFieldTable`](RegDumpFieldTable) gets it from the table; any other
/// value lists its fields itself, as `#[easy_regs]` derives for its bitfields.
pub trait RegDumpFields: RegisterValue {
    fn reg_dump_fields(self) -> Vec<RegDumpField>;
}

/// One bitfield of a register value: `width` bits from bit `lsb`.
#[derive(Clone, Copy)]
pub struct RegDumpFieldDesc {
    pub name: &'static str,
    pub lsb: u32,
    pub width: u32,
    /// Text of the field, read from the low 64 bits of the value. `None`
    /// reports the field as an unsigned integer.
    pub debug: Option<fn(RegData) -> String>,
}

impl RegDumpFieldDesc {
    pub const fn new(name: &'static str, lsb: u32, width: u32) -> Self {
        Self {
            name,
            lsb,
            width,
            debug: None,
        }
    }

    /// A field `debug` describes in text.
    pub const fn with_debug(name: &'static str, lsb: u32, width: u32, debug: fn(RegData) -> String) -> Self {
        Self {
            name,
            lsb,
            width,
            debug: Some(debug),
        }
    }
}

/// A register value whose bitfields a constant table describes; it implements
/// [`RegDumpFields`] through the table, and no field needs an accessor.
///
/// ```
/// use bilge::prelude::*;
/// use register_framework::{reg_dump, RegDesc, RegDumpFieldDesc, RegDumpFieldTable, RegisterMap};
///
/// #[bitsize(32)]
/// #[derive(Clone, Copy, DebugBits, FromBits)]
/// struct Status {
///     mode: u3,
///     level: u5,
///     fault: bool,
///     padding: u23,
/// }
///
/// impl RegDumpFieldTable for Status {
///     const FIELDS: &[RegDumpFieldDesc] = &[
///         RegDumpFieldDesc::new("mode", 0, 3),
///         RegDumpFieldDesc::new("level", 3, 5),
///         RegDumpFieldDesc::new("fault", 8, 1),
///     ];
/// }
///
/// let mut map = RegisterMap::<()>::new(0x100, "D").unwrap();
/// let status = map.create_reg::<Status, 0>(RegDesc::new("STATUS", 0, 32), None).unwrap();
/// map.finish().unwrap();
/// status.write(Status::new(u3::new(0), u5::new(0x1a), false));
/// assert_eq!(reg_dump!(&status).to_string(), "  D.STATUS = 0x000000d0 {mode=0, level=0x1a, fault=0}\n");
/// ```
pub trait RegDumpFieldTable: RegisterValue {
    const FIELDS: &'static [RegDumpFieldDesc];
}

/// The fields of `table` sliced out of a value of `bits` bits.
fn table_fields(raw: &WideRegData, bits: u32, table: &[RegDumpFieldDesc]) -> Vec<RegDumpField> {
    table
        .iter()
        .map(|field| {
            assert!(
                field.width != 0 && field.lsb < bits && field.width <= bits - field.lsb,
                "dump field outside register width"
            );
            let value = if let Some(debug) = field.debug {
                RegDumpFieldValue::debug(debug(raw.low_u64()))
            } else if bits <= 64 {
                RegDumpFieldValue::unsigned(raw.low_u64() >> field.lsb & low_mask(field.width), field.width as u8)
            } else {
                let mut part = *raw;
                part.shift_right(field.lsb, MAX_WORDS);
                part.and(&WideRegData::mask(field.width), MAX_WORDS);
                let limbs = WideRegData::limbs(field.width);
                if field.width > 64 {
                    RegDumpFieldValue::Wide(part.words()[..limbs].iter().copied().collect())
                } else {
                    RegDumpFieldValue::unsigned(part.low_u64(), field.width as u8)
                }
            };
            RegDumpField {
                name: field.name,
                value,
            }
        })
        .collect()
}

impl<T: RegDumpFieldTable> RegDumpFields for T {
    #[inline]
    fn reg_dump_fields(self) -> Vec<RegDumpField> {
        table_fields(&self.into_raw().into_wide(), T::BITS as u32, T::FIELDS)
    }
}

macro_rules! no_dump_fields {
    ($($ty:ty),* $(,)?) => {
        $(impl RegDumpFields for $ty {
            fn reg_dump_fields(self) -> Vec<RegDumpField> {
                Vec::new()
            }
        })*
    };
}
no_dump_fields!(u8, u16, u32, u64);
impl<const BITS: usize> RegDumpFields for WideValue<BITS> {
    fn reg_dump_fields(self) -> Vec<RegDumpField> {
        Vec::new()
    }
}

/// One element of a dumped register.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegDumpEntry {
    pub name: String,
    /// Low 64 bits of the value.
    pub raw: RegData,
    pub width_bits: u32,
    /// Every 64-bit limb of a wide value, least significant first; empty otherwise.
    pub words: Box<[u64]>,
    pub fields: Vec<RegDumpField>,
}

impl RegDumpEntry {
    /// Raw value, zero-padded to the register width.
    pub fn fmt_raw(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.width_bits {
            0..=8 => write!(f, "0x{:02x}", self.raw & 0xff),
            9..=16 => write!(f, "0x{:04x}", self.raw & 0xffff),
            17..=32 => write!(f, "0x{:08x}", self.raw & 0xffff_ffff),
            33..=64 => write!(f, "0x{:016x}", self.raw),
            _ => {
                // Most significant limb without padding, then 16 digits each.
                let top = self.words.last().expect("a wide value has limbs");
                let mut text = format!("{top:x}");
                for word in self.words[..self.words.len() - 1].iter().rev() {
                    text.push_str(&format!("{word:016x}"));
                }
                let digits = (self.width_bits as usize + 3) / 4;
                write!(f, "0x{text:0>digits$}")
            }
        }
    }
}

/// Snapshot of register values with their bitfields, for error reports and logs.
///
/// ```
/// use register_framework::{reg_dump, RegDesc, RegDump, RegView, RegisterMap};
///
/// let mut map: RegisterMap = RegisterMap::new(0x100, "D").unwrap();
/// let control: RegView<u32> = map.create_reg(RegDesc::new("CTRL", 0, 32).reset(0x201), None).unwrap();
/// map.finish().unwrap();
/// control.write(0x201);
/// let dump = reg_dump!(&control);
/// assert_eq!(dump.to_string(), "  D.CTRL = 0x00000201\n");
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegDump {
    entries: Vec<RegDumpEntry>,
}

impl RegDump {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn entries(&self) -> &[RegDumpEntry] {
        &self.entries
    }

    /// Reads one element now: its raw value and, for a bitfield, its fields.
    pub fn push<T: RegisterValue + RegDumpFields, Ctx: 'static, const RANK: usize>(
        &mut self,
        register: &RegView<T, Ctx, RANK>,
    ) -> &mut Self {
        let raw = register.raw().into_wide();
        let words: Box<[u64]> = if T::BITS > 64 {
            raw.0[..T::BITS / 64 + usize::from(T::BITS % 64 != 0)]
                .iter()
                .copied()
                .collect()
        } else {
            Box::new([])
        };
        self.entries.push(RegDumpEntry {
            name: register.diagnostic_name(),
            raw: raw.low_u64(),
            width_bits: T::BITS as u32,
            words,
            fields: register.read().reg_dump_fields(),
        });
        self
    }

    /// Adds every element of `register`; a scalar register adds itself.
    pub fn push_all<T: RegisterValue + RegDumpFields, Ctx: 'static, const RANK: usize>(
        &mut self,
        register: &RegView<T, Ctx, RANK>,
    ) -> &mut Self {
        self.push_range(register, 0..register.size())
    }

    /// Adds the elements at `indices`, in that order.
    pub fn push_range<T, Ctx, const RANK: usize, I>(
        &mut self,
        register: &RegView<T, Ctx, RANK>,
        indices: I,
    ) -> &mut Self
    where
        T: RegisterValue + RegDumpFields,
        Ctx: 'static,
        I: IntoIterator<Item = usize>,
    {
        for index in indices {
            self.push(&register.at_element(index));
        }
        self
    }

    #[inline]
    pub fn with<T: RegisterValue + RegDumpFields, Ctx: 'static, const RANK: usize>(
        mut self,
        register: &RegView<T, Ctx, RANK>,
    ) -> Self {
        self.push(register);
        self
    }

    #[inline]
    pub fn with_all<T: RegisterValue + RegDumpFields, Ctx: 'static, const RANK: usize>(
        mut self,
        register: &RegView<T, Ctx, RANK>,
    ) -> Self {
        self.push_all(register);
        self
    }

    pub fn with_range<T, Ctx, const RANK: usize, I>(mut self, register: &RegView<T, Ctx, RANK>, indices: I) -> Self
    where
        T: RegisterValue + RegDumpFields,
        Ctx: 'static,
        I: IntoIterator<Item = usize>,
    {
        self.push_range(register, indices);
        self
    }
}

impl fmt::Display for RegDump {
    /// Runs only on the error path of a device.
    #[cold]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.entries.is_empty() {
            return f.write_str("  <no registers>");
        }
        for entry in &self.entries {
            write!(f, "  {} = ", entry.name)?;
            entry.fmt_raw(f)?;
            if !entry.fields.is_empty() {
                f.write_str(" {")?;
                for (index, field) in entry.fields.iter().enumerate() {
                    if index != 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}={}", field.name, field.value)?;
                }
                f.write_str("}")?;
            }
            f.write_str("\n")?;
        }
        Ok(())
    }
}

/// Reads the given register elements into a [`RegDump`]:
///
/// ```
/// use register_framework::{reg_dump, RegDesc, RegDump, RegView, RegisterMap};
///
/// let mut map: RegisterMap = RegisterMap::new(0x100, "D").unwrap();
/// let status: RegView<u32, (), 1> = map.create_reg(RegDesc::new("STATUS", 0, 32).array(&[2], &[4]), None).unwrap();
/// map.finish().unwrap();
/// status.at(1).write(7);
/// // The macro reads one element per argument; `with_all` reads a whole array.
/// let dump = reg_dump!(status.at(0), status.at(1));
/// assert_eq!(dump.to_string(), "  D.STATUS[0] = 0x00000000\n  D.STATUS[1] = 0x00000007\n");
/// assert_eq!(RegDump::new().with_all(&status).len(), 2);
/// ```
#[macro_export]
macro_rules! reg_dump {
    () => {
        $crate::RegDump::new()
    };
    ($($register:expr),+ $(,)?) => {{
        let mut dump = $crate::RegDump::new();
        $(dump.push(&$register);)+
        dump
    }};
}

// ---------------------------------------------------------------------------
// Log output
// ---------------------------------------------------------------------------

/// One text line through the logger of the map; nothing without a logger.
#[cold]
fn write_line(core: &MapCore, level: u32, function: &str, line: &str) {
    if !core.log_enabled(level) {
        return;
    }
    // SAFETY: all pointers and lengths describe live buffers.
    unsafe {
        hlog_write(
            core.logger,
            level,
            function.as_ptr(),
            function.len(),
            ptr::null(),
            0,
            0,
            line.as_ptr(),
            line.len(),
        );
    }
}

impl<Ctx: 'static> RegisterMap<Ctx> {
    /// The layout as text: every window, with the visible register map and the
    /// view hooks for [`LayoutDetail::Full`]. No resolver runs.
    #[cold]
    #[inline(never)]
    pub fn describe_layout(&self, detail: LayoutDetail) -> String {
        describe_layout(&self.core, detail)
    }

    /// Explains a 32-bit read of `address` from the layout alone.
    #[cold]
    #[inline(never)]
    pub fn explain_address(&self, address: u64) -> String {
        self.explain_access(address, 4, RegTransactionKind::Read, None)
    }

    /// Explains one access from the layout alone. `resolved_identity` is an
    /// assumption to follow; no resolver or callback runs.
    #[cold]
    #[inline(never)]
    pub fn explain_access(
        &self,
        address: u64,
        size: u8,
        kind: RegTransactionKind,
        resolved_identity: Option<u32>,
    ) -> String {
        explain(&self.core, address, size, kind, resolved_identity)
    }

    /// Warnings of the layout: the validator's, and the identity-domain lint.
    pub fn layout_warnings(&self) -> Vec<LayoutWarning> {
        layout_warnings(&self.core)
    }

    /// Writes every line of `dump` through the logger of the map.
    pub fn log_dump(&self, level: hlog::LogLevel, dump: &RegDump) {
        let level = level as u32;
        if !self.core.log_enabled(level) {
            return;
        }
        for line in dump.to_string().lines() {
            write_line(&self.core, level, "RegDump", line);
        }
    }

    /// Hexdumps `data` as 32-bit words through the logger of the map.
    pub fn log_hexdump(&self, level: hlog::LogLevel, title: &str, data: &[u8]) {
        if !self.core.log_enabled(level as u32) {
            return;
        }
        // SAFETY: all pointers and lengths describe live buffers.
        unsafe {
            hlog_hexdump_ex(
                self.core.logger,
                level as u32,
                title.as_ptr(),
                title.len(),
                ptr::null(),
                0,
                0,
                data.as_ptr(),
                data.len(),
                4,
            );
        }
    }
}

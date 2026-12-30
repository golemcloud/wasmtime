//! Runtime snapshots: capture the state of a component instance and restore
//! it into a fresh instance of the same component.
#![cfg(all(feature = "snapshot", not(miri)))]

use wasmtime::component::{Component, Instance, Linker, Resource, ResourceType};
use wasmtime::snapshot::{FuncRefId, MemoryImage};
use wasmtime::{
    Config, Engine, InstanceAllocationStrategy, Mutability, PoolingAllocationConfig, Ref, Result,
    Store, Val,
};

/// A core module with a memory that grows, a mutable global and a funcref
/// table whose first entry changes at run time.
const STATE: &str = r#"
(component
  (core module $m
    (type $t (func (result i32)))
    (memory 1)
    (global $g (mut i32) (i32.const 0))
    (table $tab 2 funcref)
    (elem (table $tab) (i32.const 0) func $one $two)
    (func $one (result i32) i32.const 1)
    (func $two (result i32) i32.const 2)
    ;; Function 2 is neither exported nor referenced, so no funcref names it.
    (func $helper (result i32) i32.const 7)
    (func (export "mutate")
      (drop (memory.grow (i32.const 1)))
      (i32.store (i32.const 100) (i32.const 0x1234))
      (i32.store (i32.const 70000) (i32.const 0x5678))
      (global.set $g (i32.const 42))
      (table.set $tab (i32.const 0) (ref.func $two)))
    (func (export "read") (result i32)
      (i32.add
        (i32.add
          (i32.mul (memory.size) (i32.const 1000000))
          (i32.load (i32.const 100)))
        (i32.add
          (i32.add
            (if (result i32) (i32.gt_u (memory.size) (i32.const 1))
              (then (i32.load (i32.const 70000)))
              (else (i32.const 0)))
            (global.get $g))
          (i32.mul (call_indirect $tab (type $t) (i32.const 0)) (i32.const 10))))))
  (core instance $i (instantiate $m))
  (func (export "mutate") (canon lift (core func $i "mutate")))
  (func (export "read") (result u32) (canon lift (core func $i "read"))))
"#;

/// The value `read` returns after `mutate`, computed by hand: two pages, both
/// stores, the global, and the swapped table entry (2) times 10.
const MUTATED: u32 = 2_000_000 + 0x1234 + 0x5678 + 42 + 20;
/// The value `read` returns on a fresh instance.
const FRESH: u32 = 1_000_000 + 10;

struct CoreState {
    memories: Vec<(u32, Vec<u8>)>,
    globals: Vec<(u32, Val)>,
    tables: Vec<(u32, Vec<Option<FuncRefId>>)>,
}

fn capture(store: &mut Store<()>, instance: &Instance) -> Vec<CoreState> {
    let ids = instance.snapshot_func_ref_ids(&mut *store);
    instance
        .snapshot_core_instances(&mut *store)
        .into_iter()
        .map(|core| CoreState {
            memories: core
                .snapshot_memories(&mut *store)
                .into_iter()
                .map(|(i, m)| (i, m.data(&*store).to_vec()))
                .collect(),
            globals: core
                .snapshot_globals(&mut *store)
                .into_iter()
                .filter_map(|(i, g)| {
                    (g.ty(&*store).mutability() == Mutability::Var).then(|| (i, g.get(&mut *store)))
                })
                .collect(),
            tables: core
                .snapshot_tables(&mut *store)
                .into_iter()
                .map(|(i, t)| {
                    let entries = (0..t.size(&*store))
                        .map(|e| match t.get(&mut *store, e).unwrap() {
                            Ref::Func(Some(f)) => Some(ids.id(&*store, &f).unwrap()),
                            _ => None,
                        })
                        .collect();
                    (i, entries)
                })
                .collect(),
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Copy,
    Cow,
    CowFile,
}

fn restore(
    store: &mut Store<()>,
    instance: &Instance,
    state: &[CoreState],
    mode: Mode,
) -> Result<()> {
    let cores = instance.snapshot_core_instances(&mut *store);
    assert_eq!(cores.len(), state.len());
    for (core, saved) in cores.iter().zip(state) {
        let memories = core.snapshot_memories(&mut *store);
        for (index, bytes) in &saved.memories {
            let memory = memories.iter().find(|(i, _)| i == index).unwrap().1;
            let pages = (bytes.len() as u64) / 65536 - memory.size(&*store);
            memory.grow(&mut *store, pages)?;
            match mode {
                Mode::Copy => memory.data_mut(&mut *store).copy_from_slice(bytes),
                Mode::Cow => {
                    memory.snapshot_map_image(&mut *store, &MemoryImage::new(bytes.clone())?)?
                }
                Mode::CowFile => {
                    use std::io::Write;
                    let mut file = tempfile::tempfile()?;
                    file.write_all(bytes)?;
                    memory.snapshot_map_image(&mut *store, &unsafe {
                        MemoryImage::from_file(file)?
                    })?
                }
            }
        }
        let globals = core.snapshot_globals(&mut *store);
        for (index, value) in &saved.globals {
            let global = globals.iter().find(|(i, _)| i == index).unwrap().1;
            global.set(&mut *store, *value)?;
        }
        let tables = core.snapshot_tables(&mut *store);
        for (index, entries) in &saved.tables {
            let table = tables.iter().find(|(i, _)| i == index).unwrap().1;
            for (e, id) in entries.iter().enumerate() {
                let value = match id {
                    Some(id) => Ref::Func(Some(instance.snapshot_func(&mut *store, *id)?)),
                    None => Ref::Func(None),
                };
                table.set(&mut *store, e as u64, value)?;
            }
        }
    }
    Ok(())
}

fn call(store: &mut Store<()>, instance: &Instance, name: &str) -> Result<u32> {
    let f = instance.get_typed_func::<(), (u32,)>(&mut *store, name)?;
    Ok(f.call(&mut *store, ())?.0)
}

fn mutated_state(engine: &Engine, component: &Component) -> Result<Vec<CoreState>> {
    let mut store = Store::new(engine, ());
    let instance = Linker::new(engine).instantiate(&mut store, component)?;
    instance
        .get_typed_func::<(), ()>(&mut store, "mutate")?
        .call(&mut store, ())?;
    assert_eq!(call(&mut store, &instance, "read")?, MUTATED);
    Ok(capture(&mut store, &instance))
}

#[test]
fn memory_globals_and_tables_restore_by_copy_and_copy_on_write_from_bytes_or_a_file() -> Result<()>
{
    let engine = Engine::default();
    let component = Component::new(&engine, STATE)?;
    let state = mutated_state(&engine, &component)?;
    for mode in [Mode::Copy, Mode::Cow, Mode::CowFile] {
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine).instantiate(&mut store, &component)?;
        assert_eq!(call(&mut store, &instance, "read")?, FRESH);
        restore(&mut store, &instance, &state, mode)?;
        assert_eq!(call(&mut store, &instance, "read")?, MUTATED, "{mode:?}");
        // Writes after the restore stay private to this memory.
        instance
            .get_typed_func::<(), ()>(&mut store, "mutate")?
            .call(&mut store, ())?;
    }
    Ok(())
}

#[test]
fn a_reused_pooling_slot_starts_from_the_module_image_after_a_copy_on_write_restore() -> Result<()>
{
    let mut pooling = PoolingAllocationConfig::default();
    pooling
        .total_component_instances(1)
        .total_core_instances(1)
        .total_memories(1)
        .total_tables(1)
        .max_memory_size(1 << 20);
    let mut config = Config::new();
    config.allocation_strategy(InstanceAllocationStrategy::Pooling(pooling));
    let engine = Engine::new(&config)?;
    let component = Component::new(&engine, STATE)?;
    let state = mutated_state(&engine, &component)?;
    for mode in [Mode::Cow, Mode::CowFile, Mode::Cow] {
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine).instantiate(&mut store, &component)?;
        assert_eq!(call(&mut store, &instance, "read")?, FRESH);
        restore(&mut store, &instance, &state, mode)?;
        assert_eq!(call(&mut store, &instance, "read")?, MUTATED);
    }
    Ok(())
}

/// A guest that keeps handles of the host resource `r` and of its own
/// resource `g` in its memory, one per slot.
const HANDLES: &str = r#"
(component
  (import "r" (type $r (sub resource)))
  (import "make" (func $make (param "v" u32) (result (own $r))))
  (type $g (resource (rep i32)))
  (core func $gnew (canon resource.new $g))
  (core func $grep (canon resource.rep $g))
  (import "get" (func $get (param "h" (borrow $r)) (result u32)))
  (core func $make (canon lower (func $make)))
  (core func $get (canon lower (func $get)))
  (core func $drop (canon resource.drop $r))
  (core module $m
    (import "" "make" (func $make (param i32) (result i32)))
    (import "" "get" (func $get (param i32) (result i32)))
    (import "" "drop" (func $drop (param i32)))
    (import "" "gnew" (func $gnew (param i32) (result i32)))
    (import "" "grep" (func $grep (param i32) (result i32)))
    (memory (export "mem") 1)
    (func (export "make") (param $slot i32) (param $v i32)
      (i32.store (i32.mul (local.get $slot) (i32.const 4)) (call $make (local.get $v))))
    (func (export "drop") (param $slot i32)
      (call $drop (i32.load (i32.mul (local.get $slot) (i32.const 4)))))
    (func (export "get") (param $slot i32) (result i32)
      (call $get (i32.load (i32.mul (local.get $slot) (i32.const 4)))))
    (func (export "handle") (param $slot i32) (result i32)
      (i32.load (i32.mul (local.get $slot) (i32.const 4))))
    (func (export "gmake") (param $slot i32) (param $v i32)
      (i32.store (i32.mul (local.get $slot) (i32.const 4)) (call $gnew (local.get $v))))
    (func (export "gget") (param $slot i32) (result i32)
      (call $grep (i32.load (i32.mul (local.get $slot) (i32.const 4))))))
  (core instance $i (instantiate $m (with "" (instance
    (export "make" (func $make))
    (export "get" (func $get))
    (export "drop" (func $drop))
    (export "gnew" (func $gnew))
    (export "grep" (func $grep))))))
  (func (export "make") (param "slot" u32) (param "v" u32) (canon lift (core func $i "make")))
  (func (export "drop") (param "slot" u32) (canon lift (core func $i "drop")))
  (func (export "get") (param "slot" u32) (result u32) (canon lift (core func $i "get")))
  (func (export "handle") (param "slot" u32) (result u32) (canon lift (core func $i "handle")))
  (func (export "gmake") (param "slot" u32) (param "v" u32) (canon lift (core func $i "gmake")))
  (func (export "gget") (param "slot" u32) (result u32) (canon lift (core func $i "gget"))))
"#;

struct HostR;

/// The host's resource table: the value of each resource, by representation.
type Values = Vec<Option<u32>>;

fn handles_linker(engine: &Engine) -> Result<Linker<Values>> {
    let mut linker = Linker::<Values>::new(engine);
    linker
        .root()
        .resource("r", ResourceType::host::<HostR>(), |mut store, rep| {
            store.data_mut()[rep as usize] = None;
            Ok(())
        })?;
    linker.root().func_wrap("make", |mut store, (v,): (u32,)| {
        let values = store.data_mut();
        values.push(Some(v));
        Ok((Resource::<HostR>::new_own(values.len() as u32 - 1),))
    })?;
    linker
        .root()
        .func_wrap("get", |store, (h,): (Resource<HostR>,)| {
            Ok((store.data()[h.rep() as usize].unwrap(),))
        })?;
    Ok(linker)
}

fn guest(store: &mut Store<Values>, instance: &Instance, name: &str, args: &[u32]) -> Result<u32> {
    let f = instance.get_func(&mut *store, name).unwrap();
    let params: Vec<_> = args
        .iter()
        .map(|a| wasmtime::component::Val::U32(*a))
        .collect();
    let returns = f.ty(&*store).results().len();
    let mut results = vec![wasmtime::component::Val::Bool(false); returns];
    f.call(&mut *store, &params, &mut results)?;
    Ok(match results.first() {
        Some(wasmtime::component::Val::U32(v)) => *v,
        _ => 0,
    })
}

#[test]
fn handle_tables_restore_at_the_same_indices_with_recreated_host_resources() -> Result<()> {
    let engine = Engine::default();
    let component = Component::new(&engine, HANDLES)?;
    let linker = handles_linker(&engine)?;

    let mut live = Store::new(&engine, Values::new());
    let instance = linker.instantiate(&mut live, &component)?;
    guest(&mut live, &instance, "make", &[0, 10])?;
    guest(&mut live, &instance, "make", &[1, 20])?;
    guest(&mut live, &instance, "make", &[2, 30])?;
    guest(&mut live, &instance, "drop", &[1])?;
    let tables = instance.capture_handle_tables(&mut live)?;
    let core = instance.snapshot_core_instances(&mut live).remove(0);
    let memory = core.snapshot_memories(&mut live).remove(0).1;
    let bytes = memory.data(&live).to_vec();
    let saved_values = live.data().clone();
    guest(&mut live, &instance, "make", &[3, 40])?;
    let live_next_handle = guest(&mut live, &instance, "handle", &[3])?;

    // The fresh store numbers its host resources differently, and its
    // instance already holds a handle, as an initializer may leave one.
    let mut fresh = Store::new(&engine, vec![None, None, None, None, None]);
    let restored = linker.instantiate(&mut fresh, &component)?;
    guest(&mut fresh, &restored, "make", &[0, 99])?;
    let held = fresh.data().len() as u32 - 1;
    let mut recreated = Vec::new();
    let dropped = restored.restore_handle_tables(&mut fresh, &tables, |info| {
        recreated.push(info.rep);
        Ok(info.rep + 1000)
    })?;
    assert_eq!(
        dropped.iter().map(|d| d.rep).collect::<Vec<_>>(),
        vec![held]
    );
    assert_eq!(recreated, vec![0, 2]);
    let values = fresh.data_mut();
    values.resize(1003, None);
    values[1000] = saved_values[0];
    values[1002] = saved_values[2];
    let core = restored.snapshot_core_instances(&mut fresh).remove(0);
    let memory = core.snapshot_memories(&mut fresh).remove(0).1;
    memory.data_mut(&mut fresh).copy_from_slice(&bytes);

    assert_eq!(guest(&mut fresh, &restored, "get", &[0])?, 10);
    assert_eq!(guest(&mut fresh, &restored, "get", &[2])?, 30);
    guest(&mut fresh, &restored, "make", &[3, 40])?;
    assert_eq!(
        guest(&mut fresh, &restored, "handle", &[3])?,
        live_next_handle
    );
    assert_eq!(guest(&mut fresh, &restored, "get", &[3])?, 40);
    Ok(())
}

#[test]
fn a_failed_host_resource_recreation_imports_nothing() -> Result<()> {
    let engine = Engine::default();
    let component = Component::new(&engine, HANDLES)?;
    let linker = handles_linker(&engine)?;
    let mut live = Store::new(&engine, Values::new());
    let instance = linker.instantiate(&mut live, &component)?;
    guest(&mut live, &instance, "make", &[0, 10])?;
    let tables = instance.capture_handle_tables(&mut live)?;

    let mut fresh = Store::new(&engine, Values::new());
    let restored = linker.instantiate(&mut fresh, &component)?;
    guest(&mut fresh, &restored, "make", &[0, 99])?;
    let result =
        restored.restore_handle_tables(&mut fresh, &tables, |_| wasmtime::bail!("no recipe"));
    assert!(result.is_err());
    assert_eq!(guest(&mut fresh, &restored, "get", &[0])?, 99);
    Ok(())
}

#[test]
fn handle_tables_keep_the_free_list_order_guest_resources_and_the_live_handle_count() -> Result<()>
{
    let engine = Engine::default();
    let component = Component::new(&engine, HANDLES)?;
    let linker = handles_linker(&engine)?;

    let mut live = Store::new(&engine, Values::new());
    let instance = linker.instantiate(&mut live, &component)?;
    for slot in 0..5 {
        guest(&mut live, &instance, "make", &[slot, 10 * (slot + 1)])?;
    }
    guest(&mut live, &instance, "gmake", &[5, 77])?;
    // Two frees: the next allocations take slot 4's handle, then slot 2's.
    guest(&mut live, &instance, "drop", &[1])?;
    guest(&mut live, &instance, "drop", &[3])?;
    let tables = instance.capture_handle_tables(&mut live)?;
    assert_eq!(
        instance.handle_table_slots(&mut live),
        tables
            .instances
            .iter()
            .map(|t| t.slots.len())
            .sum::<usize>(),
        "the slot count, free slots included, is what the capture exports"
    );
    assert_eq!(instance.handle_table_slots(&mut live), 6);
    let core = instance.snapshot_core_instances(&mut live).remove(0);
    let bytes = core
        .snapshot_memories(&mut live)
        .remove(0)
        .1
        .data(&live)
        .to_vec();
    let saved_values = live.data().clone();
    guest(&mut live, &instance, "make", &[6, 0])?;
    guest(&mut live, &instance, "make", &[7, 0])?;
    let live_next = [
        guest(&mut live, &instance, "handle", &[6])?,
        guest(&mut live, &instance, "handle", &[7])?,
    ];
    assert_eq!(
        live_next,
        [
            guest(&mut live, &instance, "handle", &[3])?,
            guest(&mut live, &instance, "handle", &[1])?
        ]
    );

    let mut fresh = Store::new(&engine, Values::new());
    let restored = linker.instantiate(&mut fresh, &component)?;
    guest(&mut fresh, &restored, "make", &[0, 99])?;
    // The image holds four owns (three host, one guest) and replaces the
    // one the fresh instance holds: a limit of three refuses it.
    fresh.set_max_component_handles(3);
    let recreate = |info: &wasmtime::snapshot::HandleInfo| Ok(info.rep + 1000);
    assert!(
        restored
            .restore_handle_tables(&mut fresh, &tables, recreate)
            .is_err()
    );
    assert_eq!(guest(&mut fresh, &restored, "get", &[0])?, 99);
    fresh.set_max_component_handles(4);
    restored.restore_handle_tables(&mut fresh, &tables, recreate)?;
    // Restoring the same image again replaces four live handles with four:
    // it fits a limit of four only when exactly four are counted live.
    fresh.set_max_component_handles(3);
    assert!(
        restored
            .restore_handle_tables(&mut fresh, &tables, recreate)
            .is_err()
    );
    fresh.set_max_component_handles(4);
    restored.restore_handle_tables(&mut fresh, &tables, recreate)?;
    let values = fresh.data_mut();
    values.resize(1005, None);
    for rep in [0, 2, 4] {
        values[1000 + rep] = saved_values[rep];
    }
    let core = restored.snapshot_core_instances(&mut fresh).remove(0);
    let memory = core.snapshot_memories(&mut fresh).remove(0).1;
    memory.data_mut(&mut fresh).copy_from_slice(&bytes);
    fresh.set_max_component_handles(10);
    guest(&mut fresh, &restored, "make", &[6, 0])?;
    guest(&mut fresh, &restored, "make", &[7, 0])?;

    assert_eq!(guest(&mut fresh, &restored, "get", &[0])?, 10);
    assert_eq!(guest(&mut fresh, &restored, "get", &[2])?, 30);
    assert_eq!(guest(&mut fresh, &restored, "get", &[4])?, 50);
    assert_eq!(guest(&mut fresh, &restored, "gget", &[5])?, 77);
    assert_eq!(
        [
            guest(&mut fresh, &restored, "handle", &[6])?,
            guest(&mut fresh, &restored, "handle", &[7])?
        ],
        live_next
    );
    Ok(())
}

#[test]
fn a_failed_second_recreation_leaves_handles_and_the_live_count_unchanged() -> Result<()> {
    let engine = Engine::default();
    let component = Component::new(&engine, HANDLES)?;
    let linker = handles_linker(&engine)?;
    let mut live = Store::new(&engine, Values::new());
    let instance = linker.instantiate(&mut live, &component)?;
    guest(&mut live, &instance, "make", &[0, 10])?;
    guest(&mut live, &instance, "make", &[1, 20])?;
    let tables = instance.capture_handle_tables(&mut live)?;

    let mut fresh = Store::new(&engine, Values::new());
    let restored = linker.instantiate(&mut fresh, &component)?;
    guest(&mut fresh, &restored, "make", &[0, 99])?;
    let mut calls = 0;
    let result = restored.restore_handle_tables(&mut fresh, &tables, |info| {
        calls += 1;
        if calls == 2 {
            wasmtime::bail!("no recipe");
        }
        Ok(info.rep)
    });
    assert!(result.is_err());
    assert_eq!(calls, 2);
    assert_eq!(guest(&mut fresh, &restored, "get", &[0])?, 99);
    guest(&mut fresh, &restored, "make", &[1, 98])?;
    assert_eq!(guest(&mut fresh, &restored, "handle", &[1])?, 2);
    // Two handles are live, and the image replaces them with two: that fits
    // a limit of two only when exactly two are counted live.
    fresh.set_max_component_handles(1);
    assert!(
        restored
            .restore_handle_tables(&mut fresh, &tables, |i| Ok(i.rep))
            .is_err()
    );
    fresh.set_max_component_handles(2);
    restored.restore_handle_tables(&mut fresh, &tables, |i| Ok(i.rep))?;
    Ok(())
}

#[test]
fn malformed_handle_tables_are_refused_before_anything_changes() -> Result<()> {
    use wasmtime::snapshot::HandleSlot;
    let engine = Engine::default();
    let component = Component::new(&engine, HANDLES)?;
    let linker = handles_linker(&engine)?;
    let mut live = Store::new(&engine, Values::new());
    let instance = linker.instantiate(&mut live, &component)?;
    for slot in 0..4 {
        guest(&mut live, &instance, "make", &[slot, slot])?;
    }
    guest(&mut live, &instance, "drop", &[1])?;
    guest(&mut live, &instance, "drop", &[2])?;
    let good = instance.capture_handle_tables(&mut live)?;
    let table = &good.instances[0];
    assert_eq!(table.next_free, 2);
    assert_eq!(table.slots[2], HandleSlot::Free { next: 1 });
    assert_eq!(table.slots[1], HandleSlot::Free { next: 4 });

    let mut bad = Vec::new();
    let mut image = good.clone();
    image.instances[0].next_free = 0;
    bad.push(("head reaches an occupied slot", image));
    let mut image = good.clone();
    image.instances[0].slots[1] = HandleSlot::Free { next: 2 };
    bad.push(("cycle", image));
    let mut image = good.clone();
    image.instances[0].slots[2] = HandleSlot::Free { next: 4 };
    bad.push(("free slot off the list", image));
    let mut image = good.clone();
    image.instances[0].slots[1] = HandleSlot::Free { next: 9 };
    bad.push(("link leaves the table", image));
    let mut image = good.clone();
    image.instances[0].slots[0] = HandleSlot::Own { table: 99, rep: 0 };
    bad.push(("unknown resource table", image));
    // Without free slots the head must be the end of the table.
    let mut image = good.clone();
    let own = image.instances[0].slots[0];
    image.instances[0].slots = vec![own, own];
    image.instances[0].next_free = 1;
    bad.push(("full table whose head reaches an occupied slot", image));

    for (what, image) in bad {
        let mut fresh = Store::new(&engine, Values::new());
        let restored = linker.instantiate(&mut fresh, &component)?;
        guest(&mut fresh, &restored, "make", &[0, 99])?;
        let result = restored.restore_handle_tables(&mut fresh, &image, |info| Ok(info.rep));
        assert!(result.is_err(), "{what}");
        assert_eq!(guest(&mut fresh, &restored, "get", &[0])?, 99, "{what}");
        guest(&mut fresh, &restored, "make", &[1, 98])?;
        assert_eq!(guest(&mut fresh, &restored, "get", &[1])?, 98, "{what}");
    }
    Ok(())
}

#[test]
fn an_instance_inside_a_host_call_with_a_lent_handle_is_not_idle() -> Result<()> {
    use std::sync::{Arc, Mutex};
    let engine = Engine::default();
    let component = Component::new(&engine, HANDLES)?;
    let seen = Arc::new(Mutex::new((None::<Instance>, Vec::<String>::new())));
    let mut linker = Linker::<Values>::new(&engine);
    linker
        .root()
        .resource("r", ResourceType::host::<HostR>(), |_, _| Ok(()))?;
    linker.root().func_wrap("make", |_, (v,): (u32,)| {
        Ok((Resource::<HostR>::new_own(v),))
    })?;
    let inside = seen.clone();
    linker
        .root()
        .func_wrap("get", move |mut store, (_h,): (Resource<HostR>,)| {
            let mut seen = inside.lock().unwrap();
            let instance = seen.0.unwrap();
            seen.1 = instance.runtime_image_violations(&mut store);
            Ok((0u32,))
        })?;
    let mut store = Store::new(&engine, Values::new());
    let instance = linker.instantiate(&mut store, &component)?;
    seen.lock().unwrap().0 = Some(instance);
    guest(&mut store, &instance, "make", &[0, 1])?;
    assert!(instance.runtime_image_violations(&mut store).is_empty());
    guest(&mut store, &instance, "get", &[0])?;
    let violations = seen.lock().unwrap().1.join("; ");
    assert!(violations.contains("lent out"), "{violations}");
    assert!(instance.capture_handle_tables(&mut store).is_ok());
    Ok(())
}

#[tokio::test]
async fn an_instance_is_not_idle_while_the_event_loop_runs() -> Result<()> {
    let mut config = Config::new();
    config.concurrency_support(true);
    let engine = Engine::new(&config)?;
    let component = Component::new(&engine, STATE)?;
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine)
        .instantiate_async(&mut store, &component)
        .await?;
    assert!(instance.runtime_image_violations(&mut store).is_empty());
    let inside = store
        .run_concurrent(async |access| {
            access.with(|mut store| {
                (
                    instance.runtime_image_violations(&mut store),
                    instance.capture_handle_tables(&mut store).is_err(),
                )
            })
        })
        .await?;
    assert!(
        inside.0.iter().any(|v| v.contains("event loop is running")),
        "{:?}",
        inside.0
    );
    assert!(inside.1);
    assert!(instance.runtime_image_violations(&mut store).is_empty());
    Ok(())
}

/// A core module with a passive data segment and a passive element segment
/// that the guest can drop.
const SEGMENTS: &str = r#"
(component
  (core module $m
    (type $t (func (result i32)))
    (memory 1)
    (table 1 funcref)
    (data $d "\2a")
    (elem $e func $f)
    (func $f (result i32) i32.const 5)
    (func (export "drop") data.drop $d elem.drop $e)
    (func (export "init-data") (result i32)
      (memory.init $d (i32.const 0) (i32.const 0) (i32.const 1))
      (i32.load8_u (i32.const 0)))
    (func (export "init-elem") (result i32)
      (table.init $e (i32.const 0) (i32.const 0) (i32.const 1))
      (call_indirect (type $t) (i32.const 0))))
  (core instance $i (instantiate $m))
  (func (export "drop") (canon lift (core func $i "drop")))
  (func (export "init-data") (result u32) (canon lift (core func $i "init-data")))
  (func (export "init-elem") (result u32) (canon lift (core func $i "init-elem"))))
"#;

#[test]
fn dropped_data_and_element_segments_stay_dropped_after_a_restore() -> Result<()> {
    use wasmtime::snapshot::DroppedSegments;
    let engine = Engine::default();
    let component = Component::new(&engine, SEGMENTS)?;
    let fresh = |segments: Option<&DroppedSegments>| -> Result<(Store<()>, Instance)> {
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine).instantiate(&mut store, &component)?;
        if let Some(segments) = segments {
            let core = instance.snapshot_core_instances(&mut store).remove(0);
            core.snapshot_drop_segments(&mut store, segments)?;
        }
        Ok((store, instance))
    };

    let (mut live, instance) = fresh(None)?;
    let core = instance.snapshot_core_instances(&mut live).remove(0);
    assert_eq!(
        core.snapshot_dropped_segments(&mut live)?,
        DroppedSegments::default()
    );
    instance
        .get_typed_func::<(), ()>(&mut live, "drop")?
        .call(&mut live, ())?;
    let dropped = core.snapshot_dropped_segments(&mut live)?;
    assert_eq!(dropped.data.len(), 1);
    assert_eq!(dropped.elements, vec![0]);

    let (mut store, instance) = fresh(None)?;
    assert_eq!(call(&mut store, &instance, "init-data")?, 42);
    assert_eq!(call(&mut store, &instance, "init-elem")?, 5);
    let only_data = DroppedSegments {
        data: dropped.data.clone(),
        elements: vec![],
    };
    let (mut store, instance) = fresh(Some(&only_data))?;
    assert!(call(&mut store, &instance, "init-data").is_err());
    let (mut store, instance) = fresh(Some(&only_data))?;
    assert_eq!(call(&mut store, &instance, "init-elem")?, 5);
    let only_elements = DroppedSegments {
        data: vec![],
        elements: dropped.elements.clone(),
    };
    let (mut store, instance) = fresh(Some(&only_elements))?;
    assert!(call(&mut store, &instance, "init-elem").is_err());
    let (mut store, instance) = fresh(Some(&only_elements))?;
    assert_eq!(call(&mut store, &instance, "init-data")?, 42);
    Ok(())
}

#[test]
fn an_empty_image_leaves_a_pooling_slot_reusable() -> Result<()> {
    const EMPTY: &str = r#"
    (component
      (core module $m (memory 0))
      (core instance $i (instantiate $m)))
    "#;
    let mut pooling = PoolingAllocationConfig::default();
    pooling
        .total_component_instances(1)
        .total_core_instances(1)
        .total_memories(1)
        .total_tables(1);
    let mut config = Config::new();
    config.allocation_strategy(InstanceAllocationStrategy::Pooling(pooling));
    let engine = Engine::new(&config)?;
    let component = Component::new(&engine, EMPTY)?;
    for _ in 0..3 {
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine).instantiate(&mut store, &component)?;
        let core = instance.snapshot_core_instances(&mut store).remove(0);
        let memory = core.snapshot_memories(&mut store).remove(0).1;
        memory.snapshot_map_image(&mut store, &MemoryImage::new(Vec::new())?)?;
        assert_eq!(memory.data_size(&store), 0);
    }
    Ok(())
}

#[test]
fn a_restored_memory_keeps_writes_private_and_grows_with_zeroed_pages() -> Result<()> {
    const DATA: &str = r#"
    (component
      (core module $m
        (memory 1 3)
        (data (i32.const 8) "\2a")
        (func (export "load") (param i32) (result i32) (i32.load (local.get 0)))
        (func (export "store") (param i32 i32) (i32.store (local.get 0) (local.get 1)))
        (func (export "grow") (result i32) (memory.grow (i32.const 1))))
      (core instance $i (instantiate $m))
      (func (export "load") (param "a" u32) (result u32) (canon lift (core func $i "load")))
      (func (export "store") (param "a" u32) (param "v" u32) (canon lift (core func $i "store")))
      (func (export "grow") (result s32) (canon lift (core func $i "grow"))))
    "#;
    let mut pooling = PoolingAllocationConfig::default();
    pooling
        .total_component_instances(1)
        .total_core_instances(1)
        .total_memories(1)
        .total_tables(1)
        .max_memory_size(3 << 16)
        .linear_memory_keep_resident(3 << 16);
    let mut config = Config::new();
    config.allocation_strategy(InstanceAllocationStrategy::Pooling(pooling));
    let engine = Engine::new(&config)?;
    let component = Component::new(&engine, DATA)?;
    let load = |store: &mut Store<()>, instance: &Instance, a: u32| -> Result<u32> {
        let f = instance.get_typed_func::<(u32,), (u32,)>(&mut *store, "load")?;
        Ok(f.call(&mut *store, (a,))?.0)
    };
    let store_word = |store: &mut Store<()>, instance: &Instance, a: u32, v: u32| -> Result<()> {
        let f = instance.get_typed_func::<(u32, u32), ()>(&mut *store, "store")?;
        f.call(&mut *store, (a, v))
    };

    let mut live = Store::new(&engine, ());
    let instance = Linker::new(&engine).instantiate(&mut live, &component)?;
    store_word(&mut live, &instance, 8, 7)?;
    store_word(&mut live, &instance, 65532, 9)?;
    let core = instance.snapshot_core_instances(&mut live).remove(0);
    let image = MemoryImage::new(
        core.snapshot_memories(&mut live)
            .remove(0)
            .1
            .data(&live)
            .to_vec(),
    )?;
    drop(live);

    for round in 0..3 {
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine).instantiate(&mut store, &component)?;
        assert_eq!(load(&mut store, &instance, 8)?, 42, "round {round}");
        assert_eq!(load(&mut store, &instance, 65532)?, 0, "round {round}");
        let core = instance.snapshot_core_instances(&mut store).remove(0);
        let memory = core.snapshot_memories(&mut store).remove(0).1;
        memory.snapshot_map_image(&mut store, &image)?;
        assert_eq!(load(&mut store, &instance, 8)?, 7, "round {round}");
        assert_eq!(load(&mut store, &instance, 65532)?, 9, "round {round}");
        store_word(&mut store, &instance, 8, 100 + round)?;
        let grow = instance.get_typed_func::<(), (i32,)>(&mut store, "grow")?;
        assert_eq!(grow.call(&mut store, ())?.0, 1);
        assert_eq!(load(&mut store, &instance, 65536 + 16)?, 0, "round {round}");
        store_word(&mut store, &instance, 65536 + 16, 5)?;
    }
    Ok(())
}

#[test]
fn funcref_ids_name_imported_functions_and_trampolines_but_not_hidden_functions() -> Result<()> {
    let engine = Engine::default();
    let component = Component::new(&engine, STATE)?;
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine).instantiate(&mut store, &component)?;
    assert!(
        instance
            .snapshot_func(
                &mut store,
                FuncRefId::Core {
                    instance: 0,
                    func: 2
                }
            )
            .is_err()
    );
    assert!(
        instance
            .snapshot_func(
                &mut store,
                FuncRefId::Core {
                    instance: 0,
                    func: 99
                }
            )
            .is_err()
    );
    assert!(
        instance
            .snapshot_func(
                &mut store,
                FuncRefId::Core {
                    instance: 0,
                    func: 0
                }
            )
            .is_ok()
    );

    let component = Component::new(&engine, HANDLES)?;
    let linker = handles_linker(&engine)?;
    let mut stores = Vec::new();
    for _ in 0..2 {
        let mut store = Store::new(&engine, Values::new());
        let instance = linker.instantiate(&mut store, &component)?;
        stores.push((store, instance));
    }
    let mut trampolines = 0;
    for (store, instance) in &mut stores {
        let ids = instance.snapshot_func_ref_ids(&mut *store);
        // The core module imports five functions; each is a funcref.
        for func in 0..5 {
            let id = FuncRefId::Core { instance: 0, func };
            let f = instance.snapshot_func(&mut *store, id)?;
            assert_eq!(ids.id(&*store, &f), Some(id));
        }
        let mut i = 0;
        while let Ok(f) = instance.snapshot_func(&mut *store, FuncRefId::Trampoline(i)) {
            assert_eq!(ids.id(&*store, &f), Some(FuncRefId::Trampoline(i)));
            i += 1;
        }
        assert!(i > 0);
        trampolines = i;
    }
    assert!(trampolines >= 5);
    Ok(())
}

#[cfg(feature = "gc-copying")]
mod gc {
    use super::*;
    use wasmtime::Collector;

    /// A linked list of GC structs whose nodes also hold a function
    /// reference. The head is an `anyref`, so reading the list casts, which
    /// checks the type index in each object header.
    const LIST: &str = r#"
    (component
      (core module $m
        (type $f (func (result i32)))
        (type $node (struct (field i32) (field (ref null $f)) (field (ref null $node))))
        (global $head (mut anyref) (ref.null any))
        (func $one (type $f) i32.const 1)
        (func $three (type $f) i32.const 3)
        (elem declare func $one $three)
        (func (export "push") (param $v i32) (param $which i32)
          (global.set $head
            (struct.new $node
              (local.get $v)
              (if (result (ref null $f)) (local.get $which)
                (then (ref.func $three))
                (else (ref.func $one)))
              (ref.cast (ref null $node) (global.get $head)))))
        (func (export "sum") (result i32)
          (local $n (ref null $node)) (local $s i32)
          (local.set $n (ref.cast (ref null $node) (global.get $head)))
          (block $done
            (loop $l
              (br_if $done (ref.is_null (local.get $n)))
              (local.set $s
                (i32.add (local.get $s)
                  (i32.mul
                    (struct.get $node 0 (local.get $n))
                    (call_ref $f (struct.get $node 1 (local.get $n))))))
              (local.set $n (struct.get $node 2 (local.get $n)))
              (br $l)))
          (local.get $s)))
      (core instance $i (instantiate $m))
      (func (export "push") (param "v" u32) (param "which" u32) (canon lift (core func $i "push")))
      (func (export "sum") (result u32) (canon lift (core func $i "sum"))))
    "#;

    /// Types an engine registers before the component, so that the
    /// component's types get other engine-wide indices.
    const OTHER_TYPES: &str = r#"
    (module
      (type (struct (field i64) (field i64)))
      (type (array (mut i8)))
      (type (struct (field f32))))
    "#;

    fn engine() -> Result<Engine> {
        let mut config = Config::new();
        config.wasm_gc(true);
        config.wasm_function_references(true);
        config.collector(Collector::Copying);
        Engine::new(&config)
    }

    async fn sum<T: Send + 'static>(store: &mut Store<T>, instance: &Instance) -> Result<u32> {
        let f = instance.get_typed_func::<(), (u32,)>(&mut *store, "sum")?;
        Ok(f.call_async(&mut *store, ()).await?.0)
    }

    #[tokio::test]
    async fn the_gc_heap_restores_into_an_engine_that_numbers_types_differently() -> Result<()> {
        let live_engine = engine()?;
        let component = Component::new(&live_engine, LIST)?;
        let mut live = Store::new(&live_engine, ());
        let instance = Linker::new(&live_engine)
            .instantiate_async(&mut live, &component)
            .await?;
        let push = instance.get_typed_func::<(u32, u32), ()>(&mut live, "push")?;
        for (v, which) in [(5, 0), (7, 1), (11, 0), (13, 1)] {
            push.call_async(&mut live, (v, which)).await?;
        }
        // Garbage that a collection removes before the capture.
        live.gc_async(None).await?;
        let expected = 5 + 7 * 3 + 11 + 13 * 3;
        assert_eq!(sum(&mut live, &instance).await?, expected);

        let ids = instance.snapshot_func_ref_ids(&mut live);
        let heap = instance.snapshot_gc_heap(&mut live, &ids)?.unwrap();
        let core = instance.snapshot_core_instances(&mut live).remove(0);
        let head = core.snapshot_globals(&mut live).remove(0).1;
        let raw_head = head.snapshot_gc_ref(&mut live)?;
        assert_ne!(raw_head, 0);

        let other = engine()?;
        let _other_types = wasmtime::Module::new(&other, OTHER_TYPES)?;
        let component = Component::new(&other, LIST)?;
        let mut fresh = Store::new(&other, ());
        let restored = Linker::new(&other)
            .instantiate_async(&mut fresh, &component)
            .await?;
        assert_eq!(sum(&mut fresh, &restored).await?, 0);
        // An embedder awaits the restore inside a `Send` future.
        fn require_send<F: Send>(future: F) -> F {
            future
        }
        unsafe {
            require_send(restored.snapshot_restore_gc_heap(&mut fresh, &heap)).await?;
            let core = restored.snapshot_core_instances(&mut fresh).remove(0);
            let head = core.snapshot_globals(&mut fresh).remove(0).1;
            head.snapshot_set_gc_ref(&mut fresh, raw_head)?;
        }
        assert_eq!(sum(&mut fresh, &restored).await?, expected);
        // The same types got other engine-wide indices, and the restore
        // rewrote the object headers to them.
        let ids = restored.snapshot_func_ref_ids(&mut fresh);
        let again = restored.snapshot_gc_heap(&mut fresh, &ids)?.unwrap();
        let keys = |image: &wasmtime::snapshot::GcHeapImage| {
            let mut keys: Vec<_> = image.types.iter().map(|(_, key)| *key).collect();
            keys.sort_by_key(|k| (k.instance, k.ty));
            keys
        };
        assert_eq!(keys(&again), keys(&heap));
        for (old, key) in &heap.types {
            let new = again.types.iter().find(|(_, k)| k == key).unwrap().0;
            assert_ne!(*old, new, "{key:?}");
        }

        let push = restored.get_typed_func::<(u32, u32), ()>(&mut fresh, "push")?;
        push.call_async(&mut fresh, (17, 1)).await?;
        fresh.gc_async(None).await?;
        assert_eq!(sum(&mut fresh, &restored).await?, expected + 17 * 3);
        Ok(())
    }

    /// A struct kept alive from a global, and a table and a passive element
    /// segment that can refer to structs too.
    const ROOTS: &str = r#"
    (component
      (core module $m
        (type $s (struct (field i32)))
        (global $g (mut anyref) (ref.null any))
        (table $t 1 anyref)
        (elem $e anyref (item (struct.new $s (i32.const 3))))
        (func (export "keep") (param $v i32)
          (global.set $g (struct.new $s (local.get $v))))
        (func (export "fill") (table.set $t (i32.const 0) (struct.new $s (i32.const 2))))
        (func (export "fill-i31") (table.set $t (i32.const 0) (ref.i31 (i32.const 3))))
        (func (export "drop-elem") elem.drop $e)
        (func (export "kept") (result i32)
          (struct.get $s 0 (ref.cast (ref $s) (global.get $g)))))
      (core instance $i (instantiate $m))
      (func (export "keep") (param "v" u32) (canon lift (core func $i "keep")))
      (func (export "fill") (canon lift (core func $i "fill")))
      (func (export "fill-i31") (canon lift (core func $i "fill-i31")))
      (func (export "drop-elem") (canon lift (core func $i "drop-elem")))
      (func (export "kept") (result u32) (canon lift (core func $i "kept"))))
    "#;

    async fn run<T: Send + 'static>(
        store: &mut Store<T>,
        instance: &Instance,
        name: &str,
        args: &[u32],
    ) -> Result<u32> {
        let f = instance.get_func(&mut *store, name).unwrap();
        let params: Vec<_> = args
            .iter()
            .map(|a| wasmtime::component::Val::U32(*a))
            .collect();
        let mut results =
            vec![wasmtime::component::Val::Bool(false); f.ty(&*store).results().len()];
        f.call_async(&mut *store, &params, &mut results).await?;
        Ok(match results.first() {
            Some(wasmtime::component::Val::U32(v)) => *v,
            _ => 0,
        })
    }

    async fn roots_instance<T: Send + 'static>(store: &mut Store<T>) -> Result<Instance> {
        let component = Component::new(store.engine(), ROOTS)?;
        Linker::new(store.engine())
            .instantiate_async(&mut *store, &component)
            .await
    }

    #[tokio::test]
    async fn gc_references_in_tables_and_passive_segments_decline_capture_and_restore() -> Result<()>
    {
        let engine = engine()?;
        let mut live = Store::new(&engine, ());
        let instance = roots_instance(&mut live).await?;
        run(&mut live, &instance, "keep", &[1]).await?;
        let ids = instance.snapshot_func_ref_ids(&mut live);
        let error = instance.snapshot_gc_heap(&mut live, &ids).unwrap_err();
        assert!(
            format!("{error:#}").contains("passive element segment"),
            "{error:#}"
        );
        run(&mut live, &instance, "drop-elem", &[]).await?;
        let core = instance.snapshot_core_instances(&mut live).remove(0);
        assert!(core.snapshot_dropped_segments(&mut live).is_ok());
        let image = instance.snapshot_gc_heap(&mut live, &ids)?.unwrap();
        let raw = core
            .snapshot_globals(&mut live)
            .remove(0)
            .1
            .snapshot_gc_ref(&mut live)?;
        // An `i31ref` points to no object, but the image does not carry
        // table values, so it declines too.
        for fill in ["fill-i31", "fill"] {
            run(&mut live, &instance, fill, &[]).await?;
            let error = instance.snapshot_gc_heap(&mut live, &ids).unwrap_err();
            assert!(
                format!("{error:#}").contains("table element"),
                "{fill}: {error:#}"
            );
        }

        // A fresh instance still holds its passive segment.
        let mut fresh = Store::new(&engine, ());
        let restored = roots_instance(&mut fresh).await?;
        run(&mut fresh, &restored, "keep", &[9]).await?;
        assert!(
            unsafe { restored.snapshot_restore_gc_heap(&mut fresh, &image) }
                .await
                .is_err()
        );
        assert_eq!(run(&mut fresh, &restored, "kept", &[]).await?, 9);
        run(&mut fresh, &restored, "drop-elem", &[]).await?;
        run(&mut fresh, &restored, "fill", &[]).await?;
        let error = unsafe { restored.snapshot_restore_gc_heap(&mut fresh, &image) }
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("table element"), "{error:#}");
        assert_eq!(run(&mut fresh, &restored, "kept", &[]).await?, 9);

        let mut fresh = Store::new(&engine, ());
        let restored = roots_instance(&mut fresh).await?;
        run(&mut fresh, &restored, "drop-elem", &[]).await?;
        unsafe {
            restored
                .snapshot_restore_gc_heap(&mut fresh, &image)
                .await?;
            let core = restored.snapshot_core_instances(&mut fresh).remove(0);
            let global = core.snapshot_globals(&mut fresh).remove(0).1;
            global.snapshot_set_gc_ref(&mut fresh, raw)?;
        }
        assert_eq!(run(&mut fresh, &restored, "kept", &[]).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn only_the_copying_collector_heap_is_imaged() -> Result<()> {
        let mut config = Config::new();
        config.wasm_gc(true);
        config.wasm_function_references(true);
        config.collector(Collector::DeferredReferenceCounting);
        let engine = Engine::new(&config)?;
        let mut store = Store::new(&engine, ());
        let instance = roots_instance(&mut store).await?;
        run(&mut store, &instance, "drop-elem", &[]).await?;
        run(&mut store, &instance, "keep", &[1]).await?;
        let ids = instance.snapshot_func_ref_ids(&mut store);
        let error = instance.snapshot_gc_heap(&mut store, &ids).unwrap_err();
        assert!(
            format!("{error:#}").contains("copying collector"),
            "{error:#}"
        );
        let core = instance.snapshot_core_instances(&mut store).remove(0);
        let global = core.snapshot_globals(&mut store).remove(0).1;
        assert!(unsafe { global.snapshot_set_gc_ref(&mut store, 0) }.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_restore_that_the_limiter_refuses_leaves_the_heap_unchanged() -> Result<()> {
        let engine = engine()?;
        let component = Component::new(&engine, LIST)?;
        let mut live = Store::new(&engine, ());
        let instance = Linker::new(&engine)
            .instantiate_async(&mut live, &component)
            .await?;
        let push = instance.get_typed_func::<(u32, u32), ()>(&mut live, "push")?;
        for v in 0..20_000 {
            push.call_async(&mut live, (v, 0)).await?;
        }
        let expected = sum(&mut live, &instance).await?;
        let ids = instance.snapshot_func_ref_ids(&mut live);
        let heap = instance.snapshot_gc_heap(&mut live, &ids)?.unwrap();
        let needed = heap.state[1].max(heap.state[3]) as usize;

        let limits = |size| {
            wasmtime::StoreLimitsBuilder::new()
                .memory_size(size)
                .build()
        };
        let mut fresh = Store::new(&engine, limits(needed / 2));
        fresh.limiter(|l| l);
        let restored = Linker::new(&engine)
            .instantiate_async(&mut fresh, &component)
            .await?;
        let push = restored.get_typed_func::<(u32, u32), ()>(&mut fresh, "push")?;
        push.call_async(&mut fresh, (5, 0)).await?;
        let error = unsafe { restored.snapshot_restore_gc_heap(&mut fresh, &heap) }
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("grow"), "{error:#}");
        assert_eq!(sum(&mut fresh, &restored).await?, 5);
        assert_ne!(expected, 5);
        Ok(())
    }

    /// One retained byte array, garbage arrays, and a check that reads a
    /// byte of the retained array, so that a lost root fails the check.
    const GROWTH: &str = r#"
    (component
      (core module $m
        (type $bytes (array (mut i8)))
        (global $head (mut anyref) (ref.null any))
        (func (export "retain") (param $n i32)
          (local $a (ref $bytes))
          (local.set $a (array.new_default $bytes (local.get $n)))
          (array.set $bytes (local.get $a)
            (i32.sub (local.get $n) (i32.const 1)) (i32.const 7))
          (global.set $head (local.get $a)))
        (func (export "garbage") (param $n i32)
          (drop (array.new_default $bytes (local.get $n))))
        (func (export "clear") (global.set $head (ref.null any)))
        (func (export "last") (result i32)
          (local $a (ref $bytes))
          (local.set $a (ref.cast (ref $bytes) (global.get $head)))
          (array.get_u $bytes (local.get $a)
            (i32.sub (array.len (local.get $a)) (i32.const 1)))))
      (core instance $i (instantiate $m))
      (func (export "retain") (param "n" u32) (canon lift (core func $i "retain")))
      (func (export "garbage") (param "n" u32) (canon lift (core func $i "garbage")))
      (func (export "clear") (canon lift (core func $i "clear")))
      (func (export "last") (result u32) (canon lift (core func $i "last"))))
    "#;

    /// After a collection, the collector decides from the live set it
    /// measured whether an allocation that does not fit collects or grows
    /// the heap. A restored heap keeps that measure and its size, so the
    /// same allocations grow it as they grow the live heap.
    #[tokio::test]
    async fn a_restored_gc_heap_grows_as_the_live_heap_does() -> Result<()> {
        let engine = engine()?;
        let component = Component::new(&engine, GROWTH)?;
        let mut live = Store::new(&engine, ());
        let instance = Linker::new(&engine)
            .instantiate_async(&mut live, &component)
            .await?;
        run(&mut live, &instance, "retain", &[420_000]).await?;
        run(&mut live, &instance, "garbage", &[4096]).await?;
        run(&mut live, &instance, "garbage", &[4096]).await?;
        live.gc_async(None).await?;

        let ids = instance.snapshot_func_ref_ids(&mut live);
        let heap = instance.snapshot_gc_heap(&mut live, &ids)?.unwrap();
        assert!(heap.last_post_gc_allocated_bytes.unwrap() >= 420_000);
        let core = instance.snapshot_core_instances(&mut live).remove(0);
        let raw_head = core
            .snapshot_globals(&mut live)
            .remove(0)
            .1
            .snapshot_gc_ref(&mut live)?;

        let mut fresh = Store::new(&engine, ());
        let restored = Linker::new(&engine)
            .instantiate_async(&mut fresh, &component)
            .await?;
        unsafe {
            restored.snapshot_restore_gc_heap(&mut fresh, &heap).await?;
            let core = restored.snapshot_core_instances(&mut fresh).remove(0);
            core.snapshot_globals(&mut fresh)
                .remove(0)
                .1
                .snapshot_set_gc_ref(&mut fresh, raw_head)?;
        }
        assert_eq!(run(&mut fresh, &restored, "last", &[]).await?, 7);
        assert_eq!(fresh.gc_heap_capacity(), live.gc_heap_capacity());

        let before = live.gc_heap_capacity();
        for (store, instance) in [(&mut live, &instance), (&mut fresh, &restored)] {
            run(store, instance, "clear", &[]).await?;
            run(store, instance, "retain", &[180_000]).await?;
            assert_eq!(run(store, instance, "last", &[]).await?, 7);
        }
        assert!(
            live.gc_heap_capacity() > before,
            "the tail grows the live heap, so it tells the two heuristics apart"
        );
        assert_eq!(fresh.gc_heap_capacity(), live.gc_heap_capacity());
        Ok(())
    }
}

/// A memory of two pages with one active data segment in the second page.
const DATA_IMAGE: &str = r#"
(component
  (core module $m
    (memory 2)
    (data (i32.const 65536) "ABC")
    (func (export "mutate")
      (i32.store8 (i32.const 65536) (i32.const 0x58))
      (i32.store8 (i32.const 65540) (i32.const 0x59)))
    (func (export "grow") (drop (memory.grow (i32.const 1)))))
  (core instance $i (instantiate $m))
  (func (export "mutate") (canon lift (core func $i "mutate")))
  (func (export "grow") (canon lift (core func $i "grow"))))
"#;

#[test]
fn the_data_image_is_the_baseline_of_the_module_mapping_and_outlives_its_engine() -> Result<()> {
    for cow in [true, false] {
        let mut config = Config::new();
        config.memory_init_cow(cow);
        let engine = Engine::new(&config)?;
        let component = Component::new(&engine, DATA_IMAGE)?;
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine).instantiate(&mut store, &component)?;
        let core = instance.snapshot_core_instances(&mut store).remove(0);
        let memory = core.snapshot_memories(&mut store).remove(0).1;
        assert_eq!(&memory.data(&store)[65536..65539], b"ABC");
        instance
            .get_typed_func::<(), ()>(&mut store, "mutate")?
            .call(&mut store, ())?;
        assert_eq!(&memory.data(&store)[65536..65541], b"XBC\0Y");
        let image = memory.snapshot_data_image(&store)?;
        drop((store, instance, component, engine));

        if !cow {
            // Instantiation wrote the segment into the memory, so there is
            // no mapping.
            assert!(image.is_none(), "an image without copy-on-write");
            continue;
        }
        let image = image.expect("an image with copy-on-write");
        let host_page = image.bytes().len();
        assert_eq!(image.offset(), 65536);
        assert!(host_page >= 4096 && host_page.is_power_of_two());
        assert_eq!(
            &image.bytes()[..3],
            b"ABC",
            "the guest's writes stay private"
        );
        assert!(image.bytes()[3..].iter().all(|byte| *byte == 0));
    }
    Ok(())
}

#[test]
fn the_data_image_stays_the_module_baseline_after_a_moving_growth_and_a_remap() -> Result<()> {
    // A reservation of exactly the initial two pages, with no room to grow,
    // makes the first growth move the memory.
    let mut config = Config::new();
    config
        .memory_reservation(2 * 65536)
        .memory_reservation_for_growth(0)
        .memory_guard_size(0)
        .memory_may_move(true);
    let engine = Engine::new(&config)?;
    let component = Component::new(&engine, DATA_IMAGE)?;
    let mut store = Store::new(&engine, ());
    let instance = Linker::new(&engine).instantiate(&mut store, &component)?;
    let core = instance.snapshot_core_instances(&mut store).remove(0);
    let memory = core.snapshot_memories(&mut store).remove(0).1;
    let baseline = |store: &Store<()>| -> Result<(usize, Vec<u8>)> {
        let image = memory
            .snapshot_data_image(store)?
            .expect("the module's data image");
        Ok((image.offset(), image.bytes()[..4].to_vec()))
    };
    let expected = (65536, b"ABC\0".to_vec());
    assert_eq!(baseline(&store)?, expected);

    instance
        .get_typed_func::<(), ()>(&mut store, "mutate")?
        .call(&mut store, ())?;
    let before = memory.data_ptr(&store);
    instance
        .get_typed_func::<(), ()>(&mut store, "grow")?
        .call(&mut store, ())?;
    assert_ne!(
        memory.data_ptr(&store),
        before,
        "the growth moved the memory"
    );
    assert_eq!(memory.data_size(&store), 3 * 65536);
    assert_eq!(&memory.data(&store)[65536..65541], b"XBC\0Y");
    assert_eq!(baseline(&store)?, expected, "after a moving growth");

    let mut contents = memory.data(&store).to_vec();
    contents[65536] = b'Z';
    memory.snapshot_map_image(&mut store, &MemoryImage::new(contents)?)?;
    assert_eq!(memory.data(&store)[65536], b'Z');
    assert_eq!(baseline(&store)?, expected, "after a remap");
    Ok(())
}

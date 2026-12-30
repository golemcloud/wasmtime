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

/// Images of an instance whose tasks wait in their async callback.
#[cfg(feature = "component-model-async")]
mod suspended {
    use super::{Mode, capture};
    use std::collections::HashMap;
    use std::future::ready;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use tokio::sync::{mpsc, oneshot};
    use wasmtime::component::{
        Accessor, Component, Destination, FutureConsumer, FutureReader, GuestWriteInterceptor,
        Instance, Linker, LinkerInstance, Resource, ResourceType, RuntimeActivityKind,
        RuntimeObservation, Source as SourceOf, StreamAny, StreamConsumer, StreamProducer,
        StreamReader, StreamResult, TaskGroupId, TypedFunc, TypedFuncCallConcurrent, Val,
        VecBuffer,
    };
    use wasmtime::snapshot::{
        CallImage, HandleSlot, HandleTablesImage, HostEnd, HostEndState, LendImage, ReissuedCall,
        StreamReadImage, StreamWriteImage, SuspendedImage, SuspendedLocals, TaskAlreadyReturned,
        TransmitType, WaitableSetImage,
    };
    use wasmtime::{
        AsContextMut, Config, Engine, MemoryKind, ResourceLimiter, Result, Store, StoreContextMut,
        Trap, bail,
    };

    /// Every export takes and returns the same types, so that nothing but the
    /// export itself tells two calls apart.
    ///
    /// * `run(id, n)` makes the host calls `10 * id + 0..n` and returns their
    ///   results as decimal digits in the order of completion. `run-too` is the
    ///   same core function.
    /// * `hold(id, n)` is `run` with backpressure until its first event.
    /// * `early(id, m)` returns 7 at once and then waits for host call `id`. Then
    ///   it exits (`m` = 0), returns again (`m` = 1), cancels itself (`m` = 2),
    ///   or waits for host call `id + 1` and exits (`m` = 3).
    /// * `park(id, m)` waits for host call `id` and leaves host call `id + 1`
    ///   in a set that no task waits on (`m` = 1), in none (`m` = 0), or
    ///   cancelled (`m` = 2).
    /// * `reader` waits for a byte in a stream and returns it plus 100 times
    ///   the number of bytes. `writer(id, _)` waits for host call `id`, writes
    ///   its result into that stream, and traps if nothing reads.
    /// * `sleep` waits for an item of a stream without payload, as `wit-bindgen`
    ///   does, and returns the code of the event. `wake(id, _)` waits for host
    ///   call `id`, writes one item into that stream, and returns 1. It traps if
    ///   nothing reads.
    /// * `stream` and `future` wait for host call `id` while they hold a stream or
    ///   a future of the host.
    /// * `block(id, _)` makes a synchronous call of the host.
    /// * `spoil(id, _)` waits for host call `id`, drops the waitable set of the
    ///   second task of the instance, and returns 1.
    /// * `share` waits on the waitable set of the first task.
    /// * `leave-read(id, _)` waits for host call `id` and leaves a read of a
    ///   stream pending.
    /// * `scoped(id, c)` sets its context to `c` with `mark`, waits for host call
    ///   `id`, and returns 100 times its result plus the context that `mark`
    ///   sees then. For `c` from 10 it sets the context after it made the call.
    const GUEST: &str = r#"
(component $guest
  (type $calls (func async (param "id" u32) (result u32)))
  (import "call" (func $call (type $calls)))
  (import "open-stream" (func $open-stream (result (stream u8))))
  (import "open-future" (func $open-future (result (future u8))))
  (import "mark" (func $mark (param "context" u32) (result u32)))
  (type $bytes (stream u8))
  (type $unit (stream))
  (core module $memory (memory (export "mem") 1))
  (core instance $memory (instantiate $memory))
  (core func $call-async (canon lower (func $call) async (memory (core memory $memory "mem"))))
  (core func $call-sync (canon lower (func $call)))
  (core func $open-stream (canon lower (func $open-stream)))
  (core func $open-future (canon lower (func $open-future)))
  (core func $mark (canon lower (func $mark)))
  (core func $return (canon task.return (result u32)))
  (core func $cancel (canon task.cancel))
  (core func $set.new (canon waitable-set.new))
  (core func $set.drop (canon waitable-set.drop))
  (core func $join (canon waitable.join))
  (core func $subtask.drop (canon subtask.drop))
  (core func $subtask.cancel (canon subtask.cancel))
  (core func $context.get (canon context.get i32 0))
  (core func $context.set (canon context.set i32 0))
  (core func $backpressure.inc (canon backpressure.inc))
  (core func $backpressure.dec (canon backpressure.dec))
  (core func $stream.new (canon stream.new $bytes))
  (core func $stream.read
    (canon stream.read $bytes async (memory (core memory $memory "mem"))))
  (core func $stream.write
    (canon stream.write $bytes async (memory (core memory $memory "mem"))))
  (core func $stream.drop-readable (canon stream.drop-readable $bytes))
  (core func $stream.drop-writable (canon stream.drop-writable $bytes))
  (core func $unit.new (canon stream.new $unit))
  (core func $unit.read (canon stream.read $unit async))
  (core func $unit.write (canon stream.write $unit async))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "call-async" (func $call-async (param i32 i32) (result i32)))
    (import "" "call-sync" (func $call-sync (param i32) (result i32)))
    (import "" "open-stream" (func $open-stream (result i32)))
    (import "" "open-future" (func $open-future (result i32)))
    (import "" "mark" (func $mark (param i32) (result i32)))
    (import "" "return" (func $return (param i32)))
    (import "" "cancel" (func $cancel))
    (import "" "set.new" (func $set.new (result i32)))
    (import "" "set.drop" (func $set.drop (param i32)))
    (import "" "join" (func $join (param i32 i32)))
    (import "" "subtask.drop" (func $subtask.drop (param i32)))
    (import "" "subtask.cancel" (func $subtask.cancel (param i32) (result i32)))
    (import "" "context.get" (func $context.get (result i32)))
    (import "" "context.set" (func $context.set (param i32)))
    (import "" "backpressure.inc" (func $backpressure.inc))
    (import "" "backpressure.dec" (func $backpressure.dec))
    (import "" "stream.new" (func $stream.new (result i64)))
    (import "" "stream.read" (func $stream.read (param i32 i32 i32) (result i32)))
    (import "" "stream.write" (func $stream.write (param i32 i32 i32) (result i32)))
    (import "" "stream.drop-readable" (func $stream.drop-readable (param i32)))
    (import "" "stream.drop-writable" (func $stream.drop-writable (param i32)))
    (import "" "unit.new" (func $unit.new (result i64)))
    (import "" "unit.read" (func $unit.read (param i32 i32 i32) (result i32)))
    (import "" "unit.write" (func $unit.write (param i32 i32 i32) (result i32)))

    ;; Addresses: 256 is the writable end of the stream of `reader` or `sleep`,
    ;; 260 the buffer of `reader`, 264 the buffer of `writer`, 512 + 4 * h the address of the
    ;; result of subtask h. Task blocks start at 1024: the set, the number of
    ;; open calls, the digits so far, and the results from offset 16. `early` has
    ;; its parameters at 48 and 52.
    (global $next (mut i32) (i32.const 1024))

    ;; Turns the status of a call into its subtask handle.
    (func $pending (param $status i32) (result i32)
      (if (i32.ne (i32.and (local.get $status) (i32.const 15)) (i32.const 1))
        (then unreachable))
      (i32.shr_u (local.get $status) (i32.const 4)))
    (func $call (param $id i32) (param $result i32) (result i32)
      (local $h i32)
      (local.set $h (call $pending (call $call-async (local.get $id) (local.get $result))))
      (i32.store offset=512 (i32.shl (local.get $h) (i32.const 2)) (local.get $result))
      (local.get $h))
    (func $wait (param $set i32) (result i32)
      (i32.or (i32.shl (local.get $set) (i32.const 4)) (i32.const 2)))
    ;; Starts a task that waits for calls first..first + n.
    (func $start (param $first i32) (param $n i32) (result i32)
      (local $block i32) (local $i i32)
      (local.set $block (global.get $next))
      (global.set $next (i32.add (global.get $next) (i32.const 64)))
      (call $context.set (local.get $block))
      (i32.store (local.get $block) (call $set.new))
      (i32.store offset=4 (local.get $block) (local.get $n))
      (loop $again
        (call $join
          (call $call
            (i32.add (local.get $first) (local.get $i))
            (i32.add
              (i32.add (local.get $block) (i32.const 16))
              (i32.shl (local.get $i) (i32.const 2))))
          (i32.load (local.get $block)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $again (i32.lt_u (local.get $i) (local.get $n))))
      (call $wait (i32.load (local.get $block))))
    ;; Takes the result of a subtask and drops it.
    (func $take (param $event i32) (param $h i32) (param $status i32) (result i32)
      (if (i32.or
            (i32.ne (local.get $event) (i32.const 1))
            (i32.ne (local.get $status) (i32.const 2)))
        (then unreachable))
      (call $subtask.drop (local.get $h))
      (i32.load (i32.load offset=512 (i32.shl (local.get $h) (i32.const 2)))))

    (func (export "run") (param $id i32) (param $n i32) (result i32)
      (call $start (i32.mul (local.get $id) (i32.const 10)) (local.get $n)))
    (func $run-cb (export "run-cb") (param $event i32) (param $h i32) (param $status i32)
      (result i32)
      (local $block i32)
      (local.set $block (call $context.get))
      (i32.store offset=8 (local.get $block)
        (i32.add
          (i32.mul (i32.load offset=8 (local.get $block)) (i32.const 10))
          (call $take (local.get $event) (local.get $h) (local.get $status))))
      (i32.store offset=4 (local.get $block)
        (i32.sub (i32.load offset=4 (local.get $block)) (i32.const 1)))
      (if (i32.eqz (i32.load offset=4 (local.get $block)))
        (then
          (call $set.drop (i32.load (local.get $block)))
          (call $return (i32.load offset=8 (local.get $block)))
          (return (i32.const 0))))
      (call $wait (i32.load (local.get $block))))

    (func (export "hold") (param $id i32) (param $n i32) (result i32)
      (call $backpressure.inc)
      (call $start (i32.mul (local.get $id) (i32.const 10)) (local.get $n)))
    (func (export "hold-cb") (param i32 i32 i32) (result i32)
      (call $backpressure.dec)
      (call $run-cb (local.get 0) (local.get 1) (local.get 2)))

    (func (export "early") (param $id i32) (param $mode i32) (result i32)
      (local $wait i32)
      (call $return (i32.const 7))
      (local.set $wait (call $start (local.get $id) (i32.const 1)))
      (i32.store offset=48 (call $context.get) (local.get $id))
      (i32.store offset=52 (call $context.get) (local.get $mode))
      (local.get $wait))
    (func (export "early-cb") (param i32 i32 i32) (result i32)
      (local $block i32) (local $mode i32)
      (local.set $block (call $context.get))
      (drop (call $take (local.get 0) (local.get 1) (local.get 2)))
      (local.set $mode (i32.load offset=52 (local.get $block)))
      (i32.store offset=52 (local.get $block) (i32.const 0))
      (if (i32.eq (local.get $mode) (i32.const 1)) (then (call $return (i32.const 8))))
      (if (i32.eq (local.get $mode) (i32.const 2)) (then (call $cancel)))
      (if (i32.eq (local.get $mode) (i32.const 3))
        (then
          (call $join
            (call $call
              (i32.add (i32.load offset=48 (local.get $block)) (i32.const 1))
              (i32.add (local.get $block) (i32.const 16)))
            (i32.load (local.get $block)))
          (return (call $wait (i32.load (local.get $block))))))
      (call $set.drop (i32.load (local.get $block)))
      (i32.const 0))

    (func (export "park") (param $id i32) (param $mode i32) (result i32)
      (local $h i32)
      (local.set $h (call $call (i32.add (local.get $id) (i32.const 1)) (i32.const 400)))
      (if (i32.eq (local.get $mode) (i32.const 1))
        (then (call $join (local.get $h) (call $set.new))))
      (if (i32.eq (local.get $mode) (i32.const 2))
        (then (drop (call $subtask.cancel (local.get $h)))))
      (call $start (local.get $id) (i32.const 1)))

    (func (export "reader") (param i32 i32) (result i32)
      (local $ends i64) (local $set i32)
      (local.set $ends (call $stream.new))
      (local.set $set (call $set.new))
      (call $context.set (local.get $set))
      (i32.store (i32.const 256)
        (i32.wrap_i64 (i64.shr_u (local.get $ends) (i64.const 32))))
      ;; The read must block.
      (if (i32.ne
            (call $stream.read
              (i32.wrap_i64 (local.get $ends)) (i32.const 260) (i32.const 1))
            (i32.const -1))
        (then unreachable))
      (call $join (i32.wrap_i64 (local.get $ends)) (local.get $set))
      (call $join (i32.load (i32.const 256)) (call $set.new))
      (call $wait (local.get $set)))
    (func (export "reader-cb") (param $event i32) (param $h i32) (param $code i32) (result i32)
      (if (i32.ne (local.get $event) (i32.const 2)) (then unreachable))
      (call $stream.drop-readable (local.get $h))
      (call $set.drop (call $context.get))
      (call $return
        (i32.add
          (i32.load8_u (i32.const 260))
          (i32.mul (i32.shr_u (local.get $code) (i32.const 4)) (i32.const 100))))
      (i32.const 0))
    (func (export "writer") (param $id i32) (param i32) (result i32)
      (call $start (local.get $id) (i32.const 1)))
    (func (export "writer-cb") (param i32 i32 i32) (result i32)
      (i32.store (i32.const 264) (call $take (local.get 0) (local.get 1) (local.get 2)))
      ;; One byte is written at once, because the reader waits.
      (if (i32.ne
            (call $stream.write (i32.load (i32.const 256)) (i32.const 264) (i32.const 1))
            (i32.const 16))
        (then unreachable))
      (call $stream.drop-writable (i32.load (i32.const 256)))
      (call $return (i32.const 1))
      (i32.const 0))

    (func (export "sleep") (param i32 i32) (result i32)
      (local $ends i64) (local $set i32)
      (local.set $ends (call $unit.new))
      (local.set $set (call $set.new))
      (i32.store (i32.const 256)
        (i32.wrap_i64 (i64.shr_u (local.get $ends) (i64.const 32))))
      ;; The read must block.
      (if (i32.ne
            (call $unit.read (i32.wrap_i64 (local.get $ends)) (i32.const 0) (i32.const 1))
            (i32.const -1))
        (then unreachable))
      (call $join (i32.wrap_i64 (local.get $ends)) (local.get $set))
      (call $wait (local.get $set)))
    (func (export "sleep-cb") (param $event i32) (param i32) (param $code i32) (result i32)
      (if (i32.ne (local.get $event) (i32.const 2)) (then unreachable))
      (call $return (local.get $code))
      (i32.const 0))
    (func (export "wake-cb") (param i32 i32 i32) (result i32)
      (drop (call $take (local.get 0) (local.get 1) (local.get 2)))
      (if (i32.ne
            (call $unit.write (i32.load (i32.const 256)) (i32.const 0) (i32.const 1))
            (i32.const 16))
        (then unreachable))
      (call $return (i32.const 1))
      (i32.const 0))

    (func (export "stream") (param $id i32) (param i32) (result i32)
      (drop (call $open-stream))
      (call $start (local.get $id) (i32.const 1)))
    (func (export "future") (param $id i32) (param i32) (result i32)
      (drop (call $open-future))
      (call $start (local.get $id) (i32.const 1)))
    (func (export "block") (param $id i32) (param i32) (result i32)
      (call $return (call $call-sync (local.get $id)))
      (i32.const 0))

    (func (export "spoil") (param $id i32) (param i32) (result i32)
      (call $start (local.get $id) (i32.const 1)))
    (func (export "spoil-cb") (param i32 i32 i32) (result i32)
      (drop (call $take (local.get 0) (local.get 1) (local.get 2)))
      (call $set.drop (i32.load (i32.const 1088)))
      (call $return (i32.const 1))
      (i32.const 0))
    (func (export "share") (param i32 i32) (result i32)
      (call $wait (i32.load (i32.const 1024))))
    (func (export "leave-read") (param $id i32) (param i32) (result i32)
      (if (i32.ne
            (call $stream.read
              (i32.wrap_i64 (call $stream.new)) (i32.const 260) (i32.const 1))
            (i32.const -1))
        (then unreachable))
      (call $start (local.get $id) (i32.const 1)))
    (func (export "scoped") (param $id i32) (param $context i32) (result i32)
      (local $wait i32)
      (if (i32.lt_u (local.get $context) (i32.const 10))
        (then (drop (call $mark (local.get $context)))))
      (local.set $wait (call $start (local.get $id) (i32.const 1)))
      (if (i32.ge_u (local.get $context) (i32.const 10))
        (then (drop (call $mark (local.get $context)))))
      (local.get $wait))
    (func (export "scoped-cb") (param i32 i32 i32) (result i32)
      (call $return
        (i32.add
          (i32.mul
            (call $take (local.get 0) (local.get 1) (local.get 2))
            (i32.const 100))
          (call $mark (i32.const 0))))
      (i32.const 0)))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $memory "mem"))
    (export "call-async" (func $call-async))
    (export "call-sync" (func $call-sync))
    (export "open-stream" (func $open-stream))
    (export "open-future" (func $open-future))
    (export "mark" (func $mark))
    (export "return" (func $return))
    (export "cancel" (func $cancel))
    (export "set.new" (func $set.new))
    (export "set.drop" (func $set.drop))
    (export "join" (func $join))
    (export "subtask.drop" (func $subtask.drop))
    (export "subtask.cancel" (func $subtask.cancel))
    (export "context.get" (func $context.get))
    (export "context.set" (func $context.set))
    (export "backpressure.inc" (func $backpressure.inc))
    (export "backpressure.dec" (func $backpressure.dec))
    (export "stream.new" (func $stream.new))
    (export "stream.read" (func $stream.read))
    (export "stream.write" (func $stream.write))
    (export "stream.drop-readable" (func $stream.drop-readable))
    (export "stream.drop-writable" (func $stream.drop-writable))
    (export "unit.new" (func $unit.new))
    (export "unit.read" (func $unit.read))
    (export "unit.write" (func $unit.write))))))
  (type $f (func async (param "id" u32) (param "n" u32) (result u32)))
  (func (export "run") (type $f)
    (canon lift (core func $i "run") async (callback (core func $i "run-cb"))))
  (func (export "run-too") (type $f)
    (canon lift (core func $i "run") async (callback (core func $i "run-cb"))))
  (func (export "hold") (type $f)
    (canon lift (core func $i "hold") async (callback (core func $i "hold-cb"))))
  (func (export "early") (type $f)
    (canon lift (core func $i "early") async (callback (core func $i "early-cb"))))
  (func (export "park") (type $f)
    (canon lift (core func $i "park") async (callback (core func $i "run-cb"))))
  (func (export "reader") (type $f)
    (canon lift (core func $i "reader") async (callback (core func $i "reader-cb"))))
  (func (export "writer") (type $f)
    (canon lift (core func $i "writer") async (callback (core func $i "writer-cb"))))
  (func (export "sleep") (type $f)
    (canon lift (core func $i "sleep") async (callback (core func $i "sleep-cb"))))
  (func (export "wake") (type $f)
    (canon lift (core func $i "writer") async (callback (core func $i "wake-cb"))))
  (func (export "stream") (type $f)
    (canon lift (core func $i "stream") async (callback (core func $i "run-cb"))))
  (func (export "future") (type $f)
    (canon lift (core func $i "future") async (callback (core func $i "run-cb"))))
  (func (export "block") (type $f)
    (canon lift (core func $i "block") async (callback (core func $i "run-cb"))))
  (func (export "spoil") (type $f)
    (canon lift (core func $i "spoil") async (callback (core func $i "spoil-cb"))))
  (func (export "share") (type $f)
    (canon lift (core func $i "share") async (callback (core func $i "run-cb"))))
  (func (export "leave-read") (type $f)
    (canon lift (core func $i "leave-read") async (callback (core func $i "run-cb"))))
  (func (export "scoped") (type $f)
    (canon lift (core func $i "scoped") async (callback (core func $i "scoped-cb")))))
"#;

    struct HostR;
    struct HostQ;

    /// The host calls of a store in the order the guest made them, and the
    /// representations of the resources that it dropped, and the host's parts of
    /// its streams and futures.
    #[derive(Clone, Default)]
    struct Host(
        Arc<Mutex<Vec<(u32, Option<oneshot::Sender<u32>>)>>>,
        Arc<Mutex<Vec<u32>>>,
        Ends,
    );

    impl Host {
        async fn call(self, id: u32) -> Result<(u32,)> {
            let (tx, rx) = oneshot::channel();
            self.0.lock().unwrap().push((id, Some(tx)));
            Ok((rx.await?,))
        }

        fn ids(&self) -> Vec<u32> {
            self.0.lock().unwrap().iter().map(|(id, _)| *id).collect()
        }

        /// Completes the first pending call `id`.
        fn complete(&self, id: u32, result: u32) {
            let mut calls = self.0.lock().unwrap();
            let (_, tx) = calls
                .iter_mut()
                .find(|(other, tx)| *other == id && tx.is_some())
                .unwrap();
            tx.take().unwrap().send(result).unwrap();
        }
    }

    fn linker(engine: &Engine, host: &Host) -> Result<Linker<()>> {
        let mut linker = Linker::new(engine);
        let mut root = linker.root();
        host.2.link(&mut root)?;
        let calls = host.clone();
        root.func_wrap_concurrent("call", move |_: &Accessor<()>, (id,): (u32,)| {
            Box::pin(calls.clone().call(id))
        })?;
        root.func_wrap("open-stream", |store, (): ()| {
            Ok((StreamReader::new(store, vec![1u8])?,))
        })?;
        root.func_wrap("open-future", |store, (): ()| {
            Ok((FutureReader::new(store, async {
                wasmtime::error::Ok(1u8)
            })?,))
        })?;
        let dropped = host.1.clone();
        root.resource("r", ResourceType::host::<HostR>(), move |_, rep| {
            dropped.lock().unwrap().push(rep);
            Ok(())
        })?;
        root.resource("q", ResourceType::host::<HostQ>(), |_, _| Ok(()))?;
        root.func_wrap("open", |_, (rep,): (u32,)| {
            Ok((Resource::<HostR>::new_own(rep),))
        })?;
        root.func_wrap("look", |_, _: (Resource<HostR>,)| Ok(()))?;
        root.func_wrap("open-q", |_, (): ()| Ok((Resource::<HostQ>::new_own(5),)))?;
        let calls = host.clone();
        root.func_wrap_concurrent("get", move |_: &Accessor<()>, (r,): (Resource<HostR>,)| {
            Box::pin(calls.clone().call(r.rep()))
        })?;
        type Two = (Resource<HostR>, Resource<HostR>);
        let calls = host.clone();
        root.func_wrap_concurrent("both", move |_: &Accessor<()>, (r, _): Two| {
            Box::pin(calls.clone().call(r.rep()))
        })?;
        root.func_wrap("text-of", |mut store, (): ()| {
            let text = async { std::future::pending::<Result<String>>().await };
            let mut reader = FutureReader::new(&mut store, text)?;
            reader.set_host_end_id(&mut store, 1)?;
            Ok((reader,))
        })?;
        root.func_wrap("mark", |mut store, (context,): (u32,)| {
            if context != 0 {
                store.set_guest_task_context(Arc::new(context))?;
            }
            Ok((store.guest_task_context::<u32>()?.map_or(0, |c| *c),))
        })?;
        let calls = host.clone();
        root.func_wrap_concurrent("text", move |_: &Accessor<()>, (id,): (u32,)| {
            let call = calls.clone().call(id);
            Box::pin(async move { Ok((format!("text{}", call.await?.0),)) })
        })?;
        Ok(linker)
    }

    fn engine() -> Result<Engine> {
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        config.wasm_component_model_async_stackful(true);
        config.wasm_component_model_more_async_builtins(true);
        Engine::new(&config)
    }

    type Export = TypedFunc<(u32, u32), (u32,)>;

    /// An export call that the store runs.
    struct Running(Export, TypedFuncCallConcurrent<(), (u32, u32), (u32,)>);

    /// A store with one instance.
    struct Agent {
        store: Store<()>,
        instance: Instance,
        host: Host,
    }

    #[derive(Clone)]
    struct Image {
        core: Arc<Vec<super::CoreState>>,
        handles: HandleTablesImage,
        tasks: SuspendedImage,
        locals: SuspendedLocals,
    }

    impl Agent {
        async fn new(component: &Component) -> Result<Agent> {
            let host = Host::default();
            let mut store = Store::new(component.engine(), ());
            let instance = linker(component.engine(), &host)?
                .instantiate_async(&mut store, component)
                .await?;
            Ok(Agent {
                store,
                instance,
                host,
            })
        }

        fn start(&mut self, name: &str, id: u32, n: u32) -> Result<Running> {
            let f: Export = self.instance.get_typed_func(&mut self.store, name)?;
            let call = f.start_call_concurrent(&mut self.store, (id, n))?;
            Ok(Running(f, call))
        }

        /// Runs the store until it has nothing to do.
        async fn settle(&mut self) -> Result<()> {
            self.store
                .run_concurrent(async |_| {
                    for _ in 0..20 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
        }

        async fn complete(&mut self, id: u32, result: u32) -> Result<()> {
            self.host.complete(id, result);
            self.settle().await
        }

        async fn finish(&mut self, Running(f, call): Running) -> Result<u32> {
            let run = self
                .store
                .run_concurrent(async |accessor| f.finish_call_concurrent(accessor, call).await);
            let result = tokio::time::timeout(std::time::Duration::from_secs(20), run).await???;
            Ok(result.0)
        }

        /// Captures the tasks in the order in which the calls started.
        fn capture(&mut self) -> Result<Image> {
            self.capture_ranked(|_| ())
        }

        /// Captures the tasks in the opposite order.
        fn capture_reversed(&mut self) -> Result<Image> {
            let mut calls = 0;
            self.capture_ranked(|_| {
                calls += 1;
                std::cmp::Reverse(calls)
            })
        }

        fn capture_ranked<K: Ord>(&mut self, rank: impl FnMut(TaskGroupId) -> K) -> Result<Image> {
            let (handles, tasks, locals) =
                self.instance.capture_suspended(&mut self.store, 0, rank)?;
            Ok(Image {
                core: Arc::new(capture(&mut self.store, &self.instance)),
                handles,
                tasks,
                locals,
            })
        }

        fn refusal(&mut self) -> String {
            let error = self.instance.capture_suspended(&mut self.store, 0, |_| ());
            format!("{:#}", error.unwrap_err())
        }

        /// Creates a store without asynchronous host functions, which allows
        /// `TypedFunc::call`.
        fn sync(component: &Component) -> Result<Agent> {
            let host = Host::default();
            let mut store = Store::new(component.engine(), ());
            let mut linker = Linker::new(component.engine());
            host.2.link(&mut linker.root())?;
            let instance = linker.instantiate(&mut store, component)?;
            Ok(Agent {
                store,
                instance,
                host,
            })
        }

        /// Creates a store with everything in `image` but the tasks.
        async fn without_tasks(component: &Component, image: &Image) -> Result<Agent> {
            Agent::new(component).await?.with_state(image)
        }

        /// Restores everything in `image` but the tasks.
        fn with_state(mut self, image: &Image) -> Result<Agent> {
            super::restore(&mut self.store, &self.instance, &image.core, Mode::Cow)?;
            self.instance
                .restore_handle_tables(&mut self.store, &image.handles, |handle| Ok(handle.rep))?;
            Ok(self)
        }

        fn restore_tasks(&mut self, image: &Image, calls: Vec<ReissuedCall>) -> Result<()> {
            let ends = self.host.2.clone().restore(&mut self.store, image);
            self.restore_with(image, calls, ends)
        }

        fn restore_with(
            &mut self,
            image: &Image,
            calls: Vec<ReissuedCall>,
            ends: Vec<HostEnd>,
        ) -> Result<()> {
            let contexts = image.locals.contexts.clone();
            self.instance
                .restore_suspended(&mut self.store, &image.tasks, contexts, calls, ends)
        }

        /// Restores `image`, with new pending host calls for its calls. `ids`
        /// names those as the guest did.
        async fn restore(component: &Component, image: &Image, ids: &[u32]) -> Result<Agent> {
            let mut agent = Agent::without_tasks(component, image).await?;
            assert_eq!(image.tasks.calls.len(), ids.len());
            let mut calls = Vec::new();
            for (call, id) in image.tasks.calls.iter().zip(ids) {
                calls.push(agent.reissue(call, *id));
            }
            agent.restore_tasks(image, calls)?;
            Ok(agent)
        }

        /// Reissues `call` as the host function `call` would run it.
        fn reissue(&mut self, call: &CallImage, id: u32) -> ReissuedCall {
            let host = self.host.clone();
            call.reissue_concurrent(
                &mut self.store,
                |_| Ok(()),
                move |_: &Accessor<()>| Box::pin(host.call(id)),
            )
        }

        /// Checks that a restore has failed and that nothing can enter the
        /// instance since.
        fn assert_restore_failed(&mut self, exports: &[&str]) {
            let violations = self.instance.runtime_image_violations(&mut self.store);
            assert!(
                violations.iter().any(|v| v.contains("has failed")),
                "{violations:?}"
            );
            for name in exports {
                assert!(self.start(name, 0, 0).is_err(), "{name}");
            }
        }

        fn is_idle(&mut self) -> bool {
            self.instance
                .runtime_image_violations(&mut self.store)
                .is_empty()
        }
    }

    /// Two overlapping calls. Host calls 10 to 13 belong to the first and 20 to
    /// 22 to the second; 12 and 20 have completed.
    async fn overlapping(component: &Component) -> Result<(Agent, Running, Running)> {
        let mut agent = Agent::new(component).await?;
        let a = agent.start("run", 1, 4)?;
        let b = agent.start("run", 2, 3)?;
        agent.settle().await?;
        assert_eq!(agent.host.ids(), [10, 11, 12, 13, 20, 21, 22]);
        agent.complete(12, 3).await?;
        agent.complete(20, 1).await?;
        Ok((agent, a, b))
    }

    /// The pending calls of [`overlapping`].
    const PENDING: [u32; 5] = [10, 11, 13, 21, 22];

    /// Completes the calls of [`overlapping`] in another order than the guest
    /// made them.
    async fn complete_overlapping(agent: &mut Agent) -> Result<()> {
        for (id, result) in [(22, 3), (13, 4), (10, 1), (21, 2), (11, 2)] {
            agent.complete(id, result).await?;
        }
        Ok(())
    }

    async fn finish_overlapping(agent: &mut Agent, a: Running, b: Running) -> Result<()> {
        complete_overlapping(agent).await?;
        assert_eq!(agent.finish(a).await?, 3412);
        assert_eq!(agent.finish(b).await?, 132);
        assert!(agent.is_idle());
        Ok(())
    }

    #[tokio::test]
    async fn overlapping_calls_continue_in_a_fresh_store() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, a, b) = overlapping(&component).await?;
        let image = agent.capture()?;
        let calls = &image.tasks.calls;
        assert_eq!(
            calls.iter().map(|c| c.task).collect::<Vec<_>>(),
            [0, 0, 0, 1, 1]
        );
        drop(agent);
        drop((a, b));

        let mut agent = Agent::restore(&component, &image, &PENDING).await?;
        assert!(!agent.is_idle(), "the tasks wait for their export calls");
        assert!(agent.refusal().contains("2 restored task(s)"));
        // The parameters are ignored: the guest got them before the image.
        let a = agent.start("run", 99, 1)?;
        let b = agent.start("run", 99, 1)?;
        assert_eq!(
            agent.host.ids(),
            [0u32; 0],
            "no call starts before the event loop runs"
        );
        agent.settle().await?;
        assert_eq!(agent.host.ids(), PENDING, "the guest starts no call again");
        finish_overlapping(&mut agent, a, b).await?;

        // The next call is a new one, with the memory of the earlier ones.
        let c = agent.start("run", 3, 1)?;
        agent.settle().await?;
        agent.complete(30, 9).await?;
        assert_eq!(agent.finish(c).await?, 9);
        Ok(())
    }

    #[tokio::test]
    async fn a_capture_leaves_the_running_store_undisturbed() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, a, b) = overlapping(&component).await?;
        let first = agent.capture()?;
        let again = agent.capture()?;
        assert_eq!(first.handles, again.handles);
        assert_eq!(first.tasks, again.tasks);

        // The restored store and the captured one run side by side.
        let mut copy = Agent::restore(&component, &first, &PENDING).await?;
        let copy_a = copy.start("run", 0, 0)?;
        let copy_b = copy.start("run", 0, 0)?;
        copy.settle().await?;
        finish_overlapping(&mut copy, copy_a, copy_b).await?;
        finish_overlapping(&mut agent, a, b).await?;
        assert_eq!(agent.host.ids().len(), 7, "the guest made no call again");
        Ok(())
    }

    #[tokio::test]
    async fn an_image_of_a_restored_instance_equals_the_first_one() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, ..) = overlapping(&component).await?;
        // The free list has two entries that a restore must keep in order.
        let first = agent.capture()?;
        let mut agent = Agent::restore(&component, &first, &PENDING).await?;
        let a = agent.start("run", 0, 0)?;
        let b = agent.start("run", 0, 0)?;
        agent.settle().await?;
        let second = agent.capture()?;
        assert_eq!(second.handles, first.handles);
        assert_eq!(second.tasks, first.tasks);
        finish_overlapping(&mut agent, a, b).await?;

        // The second image, and one after more progress, work as the first.
        let mut agent = Agent::restore(&component, &second, &PENDING).await?;
        agent.start("run", 0, 0)?;
        agent.start("run", 0, 0)?;
        agent.settle().await?;
        agent.complete(22, 3).await?;
        agent.complete(13, 4).await?;
        let third = agent.capture()?;
        let mut agent = Agent::restore(&component, &third, &[10, 11, 21]).await?;
        let a = agent.start("run", 0, 0)?;
        let b = agent.start("run", 0, 0)?;
        agent.settle().await?;
        for (id, result) in [(11, 2), (21, 2), (10, 1)] {
            agent.complete(id, result).await?;
        }
        assert_eq!(agent.finish(a).await?, 3421);
        assert_eq!(agent.finish(b).await?, 132);
        Ok(())
    }

    #[tokio::test]
    async fn the_embedder_ranks_the_tasks() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, ..) = overlapping(&component).await?;
        let image = agent.capture_reversed()?;
        let tasks: Vec<_> = image.tasks.calls.iter().map(|call| call.task).collect();
        assert_eq!(tasks, [1, 1, 1, 0, 0]);
        let mut agent = Agent::restore(&component, &image, &PENDING).await?;
        let b = agent.start("run", 0, 0)?;
        let a = agent.start("run", 0, 0)?;
        agent.settle().await?;
        assert_eq!(agent.host.ids(), PENDING, "the image gives the order");
        finish_overlapping(&mut agent, a, b).await
    }

    /// The store reuses the ids of tasks and groups, so neither gives the order
    /// of the calls. The groups that the embedder got with its calls do.
    #[cfg(feature = "task-group-hook")]
    #[tokio::test]
    async fn the_task_groups_identify_the_calls() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = Agent::new(&component).await?;
        let mut calls = Vec::new();
        for id in 1..4 {
            calls.push(agent.start(if id == 2 { "run-too" } else { "run" }, id, 1)?);
        }
        agent.settle().await?;
        let groups: Vec<_> = calls.iter().map(|call| call.1.group()).collect();
        let order = [groups[2], groups[0], groups[1]];
        let image = agent
            .capture_ranked(|group| order.iter().position(|other| *other == group))?
            .tasks;
        let blocks: Vec<_> = image.tasks.iter().map(|task| task.context[0]).collect();
        assert_eq!(blocks, [1024 + 128, 1024, 1024 + 64]);
        Ok(())
    }

    #[tokio::test]
    async fn a_reissued_call_may_complete_at_once() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, ..) = overlapping(&component).await?;
        let image = agent.capture()?;
        let mut agent = Agent::without_tasks(&component, &image).await?;
        // The results by the order of the calls: 10, 11, 13, 21, 22.
        let calls = [1u32, 2, 4, 2, 3];
        let calls = image.tasks.calls.iter().zip(calls);
        let calls = calls
            .map(|(call, result)| call.reissue(&mut agent.store, ready(Ok((result,)))))
            .collect();
        agent.restore_tasks(&image, calls)?;
        let a = agent.start("run", 0, 0)?;
        // The calls of the first task are ready, but do not start yet.
        agent.settle().await?;
        assert!(agent.refusal().contains("1 restored task(s)"));
        let b = agent.start("run", 0, 0)?;
        assert_eq!(agent.finish(a).await?, 3124);
        assert_eq!(agent.finish(b).await?, 123);
        assert!(agent.is_idle());
        Ok(())
    }

    #[tokio::test]
    async fn a_waiting_stream_read_gets_the_write_of_another_task() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        for reversed in [false, true] {
            let mut agent = Agent::new(&component).await?;
            let reader = agent.start("reader", 0, 0)?;
            agent.settle().await?;
            let writer = agent.start("writer", 50, 0)?;
            agent.settle().await?;
            let image = if reversed {
                agent.capture_reversed()?
            } else {
                agent.capture()?
            };
            let read = image.tasks.streams[0].pending_read.unwrap();
            assert_eq!(read.task, u32::from(reversed));

            let mut copy = Agent::restore(&component, &image, &[50]).await?;
            let mut calls = ["reader", "writer"];
            if reversed {
                calls.reverse();
            }
            let first = copy.start(calls[0], 0, 0)?;
            copy.settle().await?;
            let second = copy.start(calls[1], 0, 0)?;
            copy.settle().await?;
            let again = copy.capture()?;
            assert_eq!(again.handles, image.handles);
            assert_eq!(again.tasks, image.tasks);
            copy.complete(50, 42).await?;
            let mut results = [copy.finish(first).await?, copy.finish(second).await?];
            if reversed {
                results.reverse();
            }
            assert_eq!(results, [142, 1]);

            agent.complete(50, 43).await?;
            assert_eq!(agent.finish(writer).await?, 1);
            assert_eq!(agent.finish(reader).await?, 143);
        }
        Ok(())
    }

    /// `wit-bindgen` wakes a sleeping task with a stream without payload.
    #[tokio::test]
    async fn a_waiting_read_without_payload_gets_the_wakeup_of_another_task() -> Result<()> {
        // One item, and the writable end is still open.
        const ONE_ITEM: u32 = 1 << 4;
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = Agent::new(&component).await?;
        let sleep = agent.start("sleep", 0, 0)?;
        let wake = agent.start("wake", 50, 0)?;
        agent.settle().await?;
        let image = agent.capture()?;
        let read = image.tasks.streams[0].pending_read.unwrap();
        assert_eq!((read.task, read.address, read.count), (0, 0, 1));

        let mut copy = Agent::restore(&component, &image, &[50]).await?;
        let copies = (copy.start("sleep", 0, 0)?, copy.start("wake", 0, 0)?);
        copy.settle().await?;
        let again = copy.capture()?;
        assert_eq!(again.handles, image.handles);
        assert_eq!(again.tasks, image.tasks);
        copy.complete(50, 0).await?;
        assert_eq!(copy.finish(copies.0).await?, ONE_ITEM);
        assert_eq!(copy.finish(copies.1).await?, 1);

        agent.complete(50, 0).await?;
        assert_eq!(agent.finish(sleep).await?, ONE_ITEM);
        assert_eq!(agent.finish(wake).await?, 1);
        Ok(())
    }

    /// The first task drops the waitable set of the second one. That traps,
    /// because the second one waits on it. If the first task ran before the
    /// second one waits again, the set would look unused.
    #[tokio::test]
    async fn no_task_runs_before_all_tasks_were_called() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("spoil", 50, 0)?;
        agent.start("run", 1, 1)?;
        agent.settle().await?;
        let image = agent.capture()?;
        let error = agent.complete(50, 1).await.unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&Trap::WaitableSetDropHasWaiters));

        let mut agent = Agent::without_tasks(&component, &image).await?;
        let started = Arc::new(Mutex::new(Vec::new()));
        let calls = image.tasks.calls.iter().map(|call| {
            let (started, task) = (started.clone(), call.task);
            call.reissue_concurrent(
                &mut agent.store,
                move |_| {
                    started.lock().unwrap().push(task);
                    Ok(())
                },
                move |_: &Accessor<()>| {
                    Box::pin(async move {
                        if task == 1 {
                            std::future::pending::<()>().await;
                        }
                        Ok((1u32,))
                    })
                },
            )
        });
        let calls = calls.collect();
        agent.restore_tasks(&image, calls)?;
        agent.start("spoil", 0, 0)?;
        agent.settle().await?;
        assert!(started.lock().unwrap().is_empty());
        assert!(agent.refusal().contains("1 restored task(s)"));
        agent.start("run", 0, 0)?;
        let error = agent.settle().await.unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&Trap::WaitableSetDropHasWaiters));
        assert_eq!(*started.lock().unwrap(), [0, 1]);
        Ok(())
    }

    /// Each task has a context of the embedder, which a reissued call and a
    /// new call of the continued callback see.
    #[tokio::test]
    async fn the_contexts_of_tasks_are_restored() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = Agent::new(&component).await?;
        let contexts = [5, 0, 7];
        let mut originals = Vec::new();
        for (id, context) in (50..).zip(contexts) {
            originals.push(agent.start("scoped", id, context)?);
        }
        agent.settle().await?;
        let mut image = agent.capture()?;
        let captured = |image: &Image| -> Vec<u32> {
            let contexts = image.locals.contexts.iter();
            contexts
                .map(|c| c.as_ref().map_or(0, |c| *c.downcast_ref::<u32>().unwrap()))
                .collect()
        };
        assert_eq!(captured(&image), contexts);

        // Another process would give equal contexts, not the same ones.
        for context in image.locals.contexts.iter_mut().flatten() {
            *context = Arc::new(context.downcast_ref::<u32>().unwrap() + 1);
        }
        let mut copy = Agent::without_tasks(&component, &image).await?;
        let wrong = Image {
            locals: SuspendedLocals::default(),
            ..image.clone()
        };
        let mut before = Vec::new();
        let mut calls = |copy: &mut Agent| -> Vec<ReissuedCall> {
            let calls = image.tasks.calls.iter().map(|call| {
                let seen = Arc::new(Mutex::new(None));
                before.push(seen.clone());
                call.reissue_concurrent(
                    &mut copy.store,
                    move |mut store| {
                        *seen.lock().unwrap() = store.guest_task_context::<u32>()?.map(|c| *c);
                        Ok(())
                    },
                    move |accessor: &Accessor<()>| {
                        Box::pin(async move {
                            Ok((accessor.guest_task_context::<u32>()?.map_or(0, |c| *c),))
                        })
                    },
                )
            });
            calls.collect()
        };
        let reissued = calls(&mut copy);
        assert!(copy.restore_tasks(&wrong, reissued).is_err());
        assert!(copy.is_idle());
        let reissued = calls(&mut copy);
        copy.restore_tasks(&image, reissued)?;
        let running = [
            copy.start("scoped", 0, 0)?,
            copy.start("scoped", 0, 0)?,
            copy.start("scoped", 0, 0)?,
        ];
        for (call, expected) in running.into_iter().zip([606, 0, 808]) {
            assert_eq!(copy.finish(call).await?, expected);
        }
        let before: Vec<_> = before[3..].iter().map(|c| *c.lock().unwrap()).collect();
        assert_eq!(before, [Some(6), None, Some(8)]);

        // The captured store and a second image keep the first contexts.
        assert_eq!(captured(&agent.capture()?), contexts);
        for ((id, call), context) in (50..).zip(originals).zip(contexts) {
            agent.complete(id, 1).await?;
            assert_eq!(agent.finish(call).await?, 100 + context);
        }
        Ok(())
    }

    /// The host call still has the context from before, and a reissued call
    /// would get the new one.
    #[tokio::test]
    async fn a_context_that_changed_during_a_host_call_is_refused() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = Agent::new(&component).await?;
        let call = agent.start("scoped", 50, 12)?;
        agent.settle().await?;
        let refusal = agent.refusal();
        assert!(refusal.contains("another embedder context"), "{refusal}");
        agent.complete(50, 1).await?;
        assert_eq!(agent.finish(call).await?, 112);
        Ok(())
    }

    /// Dropping a call gives up its result only. Its task continues.
    #[tokio::test]
    async fn a_dropped_call_still_continues_its_task() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, ..) = overlapping(&component).await?;
        let image = agent.capture()?;
        for before_the_last_call in [true, false] {
            let mut agent = Agent::restore(&component, &image, &PENDING).await?;
            let mut a = Some(agent.start("run", 0, 0)?);
            if before_the_last_call {
                agent.settle().await?;
                a = None;
            }
            let b = agent.start("run", 0, 0)?;
            agent.settle().await?;
            assert_eq!(agent.host.ids(), PENDING);
            drop(a);
            complete_overlapping(&mut agent).await?;
            assert_eq!(agent.finish(b).await?, 132);
            assert!(agent.is_idle());
        }
        Ok(())
    }

    /// A drain waits for a restored task only after the call of its export.
    #[tokio::test]
    async fn a_drain_does_not_wait_for_restored_tasks_without_a_call() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, ..) = overlapping(&component).await?;
        let image = agent.capture()?;
        let mut agent = Agent::restore(&component, &image, &PENDING).await?;
        agent.store.run_concurrent_and_drain(async |_| {}).await?;
        assert!(agent.refusal().contains("2 restored task(s)"));
        agent.start("run", 0, 0)?;
        let drain = agent.store.run_concurrent_and_drain(async |_| {}).await;
        let error = drain.unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&Trap::AsyncDeadlock));
        Ok(())
    }

    /// `call_async` borrows the store until its task is done.
    #[tokio::test]
    async fn only_the_last_call_can_borrow_the_store() -> Result<()> {
        async fn timeout(agent: &mut Agent) -> bool {
            let f: Export = agent
                .instance
                .get_typed_func(&mut agent.store, "run")
                .unwrap();
            let call = f.call_async(&mut agent.store, (0, 0));
            let time = std::time::Duration::from_millis(50);
            match tokio::time::timeout(time, call).await {
                Err(_) => true,
                Ok(result) => {
                    let error = result.unwrap_err();
                    assert_eq!(error.downcast_ref(), Some(&Trap::AsyncDeadlock));
                    false
                }
            }
        }
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, ..) = overlapping(&component).await?;
        let image = agent.capture()?;

        // Nothing can make the second call.
        let mut agent = Agent::restore(&component, &image, &PENDING).await?;
        assert!(!timeout(&mut agent).await);

        // The store has other work, so this is no deadlock yet. The dropped
        // call counts as the first one.
        let mut agent = Agent::restore(&component, &image, &PENDING).await?;
        agent.store.spawn(async |_| std::future::pending().await)?;
        assert!(timeout(&mut agent).await);
        assert!(agent.host.ids().is_empty());
        let b = agent.start("run", 0, 0)?;
        agent.settle().await?;
        complete_overlapping(&mut agent).await?;
        assert_eq!(agent.finish(b).await?, 132);

        // The last call waits for the host calls, and is dropped then.
        let mut agent = Agent::restore(&component, &image, &PENDING).await?;
        let a = agent.start("run", 0, 0)?;
        assert!(timeout(&mut agent).await);
        assert_eq!(agent.host.ids(), PENDING);
        complete_overlapping(&mut agent).await?;
        assert_eq!(agent.finish(a).await?, 3412);
        assert!(agent.is_idle());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_start_of_a_host_call_poisons_the_store() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, ..) = overlapping(&component).await?;
        let image = agent.capture()?;
        let mut agent = Agent::without_tasks(&component, &image).await?;
        let started = Arc::new(Mutex::new(0));
        let calls = image.tasks.calls.iter().enumerate().map(|(i, call)| {
            let (started, host) = (started.clone(), agent.host.clone());
            call.reissue_concurrent(
                &mut agent.store,
                move |_| {
                    if i == 1 {
                        bail!("no permission");
                    }
                    *started.lock().unwrap() += 1;
                    Ok(())
                },
                move |_: &Accessor<()>| Box::pin(host.call(0)),
            )
        });
        let calls = calls.collect();
        agent.restore_tasks(&image, calls)?;
        agent.start("run", 0, 0)?;
        agent.start("run", 0, 0)?;
        let error = agent.settle().await.unwrap_err();
        assert!(error.to_string().contains("no permission"), "{error}");
        assert_eq!(*started.lock().unwrap(), 1);
        assert!(agent.host.ids().is_empty());
        assert!(agent.start("run", 1, 1).is_err());
        assert!(agent.refusal().contains("poisoned"));
        Ok(())
    }

    /// `run(id, _)` waits for a string of the host and returns its address plus
    /// its last byte. `realloc` puts the string into the last page of the
    /// memory, and `grow` adds a page.
    const TEXT: &str = r#"
(component
  (import "text" (func $text async (param "id" u32) (result string)))
  (core module $memory
    (memory (export "mem") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (i32.sub (i32.mul (memory.size) (i32.const 65536)) (i32.const 4096))))
  (core instance $memory (instantiate $memory))
  (core func $text (canon lower (func $text) async
    (memory (core memory $memory "mem")) (realloc (core func $memory "realloc"))))
  (core func $return (canon task.return (result u32)))
  (core func $set.new (canon waitable-set.new))
  (core func $join (canon waitable.join))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "text" (func $text (param i32 i32) (result i32)))
    (import "" "return" (func $return (param i32)))
    (import "" "set.new" (func $set.new (result i32)))
    (import "" "join" (func $join (param i32 i32)))
    (func (export "run") (param i32 i32) (result i32)
      (local $set i32)
      (local.set $set (call $set.new))
      (call $join
        (i32.shr_u (call $text (local.get 0) (i32.const 16)) (i32.const 4))
        (local.get $set))
      (i32.or (i32.shl (local.get $set) (i32.const 4)) (i32.const 2)))
    (func (export "run-cb") (param i32 i32 i32) (result i32)
      (call $return (i32.add
        (i32.load (i32.const 16))
        (i32.load8_u (i32.sub
          (i32.add (i32.load (i32.const 16)) (i32.load (i32.const 20)))
          (i32.const 1)))))
      (i32.const 0))
    (func (export "grow") (param i32 i32) (result i32)
      (call $return (memory.grow (i32.const 1)))
      (i32.const 0)))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $memory "mem"))
    (export "text" (func $text))
    (export "return" (func $return))
    (export "set.new" (func $set.new))
    (export "join" (func $join))))))
  (type $f (func async (param "id" u32) (param "n" u32) (result u32)))
  (func (export "run") (type $f)
    (canon lift (core func $i "run") async (callback (core func $i "run-cb"))))
  (func (export "grow") (type $f)
    (canon lift (core func $i "grow") async (callback (core func $i "run-cb")))))
"#;

    #[tokio::test]
    async fn a_result_goes_through_realloc_into_a_memory_that_grew() -> Result<()> {
        // No room to grow in place, so that a growth moves the memory.
        let mut config = Config::new();
        config
            .wasm_component_model_async(true)
            .memory_reservation(65536)
            .memory_reservation_for_growth(0)
            .memory_guard_size(0)
            .memory_may_move(true);
        let component = Component::new(&Engine::new(&config)?, TEXT)?;
        let mut agent = Agent::new(&component).await?;
        let run = agent.start("run", 50, 0)?;
        agent.settle().await?;
        let image = agent.capture()?;

        let mut copy = Agent::without_tasks(&component, &image).await?;
        let host = copy.host.clone();
        let call = image.tasks.calls[0].reissue(&mut copy.store, async move {
            Ok((format!("more text{}", host.call(50).await?.0),))
        });
        copy.restore_tasks(&image, vec![call])?;
        let copy_run = copy.start("run", 0, 0)?;
        copy.settle().await?;

        for (mut agent, run, digit) in [(agent, run, b'3'), (copy, copy_run, b'4')] {
            let core = agent.instance.snapshot_core_instances(&mut agent.store);
            let memory = core[0].snapshot_memories(&mut agent.store).remove(0).1;
            let address = memory.data_ptr(&agent.store);
            let grow = agent.start("grow", 0, 0)?;
            assert_eq!(agent.finish(grow).await?, 1);
            assert_ne!(memory.data_ptr(&agent.store), address, "the memory moved");
            agent.complete(50, u32::from(digit - b'0')).await?;
            let expected = 2 * 65536 - 4096 + u32::from(digit);
            assert_eq!(agent.finish(run).await?, expected);
        }
        Ok(())
    }

    /// The captured tasks have started, so backpressure must not hold back the
    /// calls that continue them, but it must hold back a new call.
    #[tokio::test]
    async fn backpressure_is_restored_for_new_calls_only() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("run", 1, 1)?;
        agent.settle().await?;
        agent.start("hold", 2, 1)?;
        agent.settle().await?;
        let image = agent.capture()?;
        assert_eq!(image.handles.instances[0].backpressure, 1);

        let mut agent = Agent::restore(&component, &image, &[10, 20]).await?;
        let run: Export = agent.instance.get_typed_func(&mut agent.store, "run")?;
        agent
            .store
            .run_concurrent(async |accessor| {
                let ready = std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(accessor.poll_ready_for_concurrent_call(*run.func(), cx))
                });
                assert!(ready.await.is_pending());
                // This future never makes its call.
                drop(run.call_concurrent(accessor, (0, 0)));
            })
            .await?;
        assert!(agent.refusal().contains("2 restored task(s)"));
        let a = agent.start("run", 0, 0)?;
        let b = agent.start("hold", 0, 0)?;
        let c = agent.start("run", 3, 1)?;
        agent.settle().await?;
        assert_eq!(agent.host.ids(), [10, 20], "the new call waits");
        assert!(agent.refusal().contains("pending call"));
        agent.complete(10, 1).await?;
        assert_eq!(agent.finish(a).await?, 1);
        assert_eq!(agent.host.ids(), [10, 20], "the new call still waits");
        agent.complete(20, 2).await?;
        assert_eq!(agent.finish(b).await?, 2);
        agent.settle().await?;
        assert_eq!(agent.host.ids(), [10, 20, 30]);

        // A call that had to wait for its start is imaged as any other.
        let image = agent.capture()?;
        agent.complete(30, 3).await?;
        assert_eq!(agent.finish(c).await?, 3);
        let mut agent = Agent::restore(&component, &image, &[30]).await?;
        let c = agent.start("run", 0, 0)?;
        agent.settle().await?;
        agent.complete(30, 4).await?;
        assert_eq!(agent.finish(c).await?, 4);
        Ok(())
    }

    #[tokio::test]
    async fn tasks_of_two_sub_instances_continue() -> Result<()> {
        let nested = format!(
            r#"
(component
  (type $calls (func async (param "id" u32) (result u32)))
  (import "call" (func $call (type $calls)))
  (import "open-stream" (func $open-stream (result (stream u8))))
  (import "open-future" (func $open-future (result (future u8))))
  (import "mark" (func $mark (param "context" u32) (result u32)))
  {GUEST}
  (instance $a (instantiate $guest
    (with "call" (func $call)) (with "open-stream" (func $open-stream))
    (with "open-future" (func $open-future))
    (with "mark" (func $mark))))
  (instance $b (instantiate $guest
    (with "call" (func $call)) (with "open-stream" (func $open-stream))
    (with "open-future" (func $open-future))
    (with "mark" (func $mark))))
  (export "run-a" (func $a "run"))
  (export "run-b" (func $b "run")))
"#
        );
        let component = Component::new(&engine()?, nested)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("run-a", 1, 2)?;
        agent.start("run-b", 2, 2)?;
        agent.settle().await?;
        let image = agent.capture()?;
        let calls = &image.tasks.calls;
        assert_eq!(
            calls[0].handle, calls[2].handle,
            "both instances use the same handles"
        );
        assert_ne!(image.tasks.tasks[0].instance, image.tasks.tasks[1].instance);

        let mut agent = Agent::restore(&component, &image, &[10, 11, 20, 21]).await?;
        let a = agent.start("run-a", 0, 0)?;
        let b = agent.start("run-b", 0, 0)?;
        agent.settle().await?;
        for (id, result) in [(21, 1), (10, 2), (11, 3), (20, 4)] {
            agent.complete(id, result).await?;
        }
        assert_eq!(agent.finish(a).await?, 23);
        assert_eq!(agent.finish(b).await?, 14);
        assert!(agent.is_idle());
        Ok(())
    }

    #[tokio::test]
    async fn a_call_of_another_export_does_not_continue_a_task() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, ..) = overlapping(&component).await?;
        let image = agent.capture()?;
        let mut agent = Agent::restore(&component, &image, &PENDING).await?;
        for wrong in ["run-too", "hold"] {
            let error = agent.start(wrong, 0, 0).err().unwrap().to_string();
            assert!(error.contains("must continue"), "{error}");
        }
        // The failed calls had no effect.
        let a = agent.start("run", 0, 0)?;
        assert!(agent.start("run-too", 0, 0).is_err());
        agent.settle().await?;
        assert!(agent.refusal().contains("1 restored task(s)"));
        let b = agent.start("run", 0, 0)?;
        agent.settle().await?;
        finish_overlapping(&mut agent, a, b).await
    }

    /// A store without asynchronous host functions allows `call`, which does
    /// not use the event loop.
    /// `swap` replaces the waitable set that `wait` waits on with a new one,
    /// which gets the same handle. That traps while the task waits. If it ran
    /// before the restored task waits again, the task would wait on the new set.
    #[tokio::test]
    async fn a_synchronous_call_cannot_run_before_the_restored_tasks_wait() -> Result<()> {
        let component = Component::new(
            &engine()?,
            r#"
(component
  (type $bytes (stream u8))
  (core module $memory (memory (export "mem") 1))
  (core instance $memory (instantiate $memory))
  (core func $set.new (canon waitable-set.new))
  (core func $set.drop (canon waitable-set.drop))
  (core func $join (canon waitable.join))
  (core func $stream.new (canon stream.new $bytes))
  (core func $stream.read
    (canon stream.read $bytes async (memory (core memory $memory "mem"))))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "set.new" (func $set.new (result i32)))
    (import "" "set.drop" (func $set.drop (param i32)))
    (import "" "join" (func $join (param i32 i32)))
    (import "" "stream.new" (func $stream.new (result i64)))
    (import "" "stream.read" (func $stream.read (param i32 i32 i32) (result i32)))
    (global $end (mut i32) (i32.const 0))
    (global $set (mut i32) (i32.const 0))
    (func (export "wait") (param i32 i32) (result i32)
      (global.set $end (i32.wrap_i64 (call $stream.new)))
      (global.set $set (call $set.new))
      (drop (call $stream.read (global.get $end) (i32.const 0) (i32.const 1)))
      (call $join (global.get $end) (global.get $set))
      (i32.or (i32.shl (global.get $set) (i32.const 4)) (i32.const 2)))
    (func (export "wait-cb") (param i32 i32 i32) (result i32) unreachable)
    (func (export "peek") (param i32 i32) (result i32) (i32.const 5))
    (func (export "swap") (param i32 i32) (result i32)
      (i32.store (i32.const 16) (i32.const 1))
      (call $join (global.get $end) (i32.const 0))
      (call $set.drop (global.get $set))
      (call $set.new)))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $memory "mem"))
    (export "set.new" (func $set.new))
    (export "set.drop" (func $set.drop))
    (export "join" (func $join))
    (export "stream.new" (func $stream.new))
    (export "stream.read" (func $stream.read))))))
  (func (export "wait") async (param "id" u32) (param "n" u32) (result u32)
    (canon lift (core func $i "wait") async (callback (core func $i "wait-cb"))))
  (func (export "peek") (param "id" u32) (param "n" u32) (result u32)
    (canon lift (core func $i "peek")))
  (func (export "swap") (param "id" u32) (param "n" u32) (result u32)
    (canon lift (core func $i "swap"))))
"#,
        )?;
        let instantiate = || -> Result<Agent> {
            let mut store = Store::new(component.engine(), ());
            let instance = Linker::new(component.engine()).instantiate(&mut store, &component)?;
            Ok(Agent {
                store,
                instance,
                host: Host::default(),
            })
        };
        let call = |agent: &mut Agent, name: &str| -> Result<u32> {
            let f: Export = agent.instance.get_typed_func(&mut agent.store, name)?;
            Ok(f.call(&mut agent.store, (0, 0))?.0)
        };
        // Whether `swap` got into the guest.
        let entered = |agent: &mut Agent| {
            let state = capture(&mut agent.store, &agent.instance);
            state.iter().any(|core| {
                let mut memories = core.memories.iter();
                memories.any(|(_, bytes)| bytes[16] != 0)
            })
        };
        let refuse = |agent: &mut Agent| {
            let error = call(agent, "swap").unwrap_err();
            assert!(error.to_string().contains("restored task"), "{error}");
            assert!(!entered(agent));
        };

        let mut agent = instantiate()?;
        agent.start("wait", 0, 0)?;
        agent.start("wait", 0, 0)?;
        agent.settle().await?;
        let image = agent.capture()?;
        assert_eq!(call(&mut agent, "peek")?, 5);
        let error = call(&mut agent, "swap").unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&Trap::WaitableSetDropHasWaiters));
        assert!(entered(&mut agent));

        let restore = || -> Result<Agent> {
            let mut agent = instantiate()?;
            super::restore(&mut agent.store, &agent.instance, &image.core, Mode::Cow)?;
            agent
                .instance
                .restore_handle_tables(&mut agent.store, &image.handles, |handle| Ok(handle.rep))?;
            agent.restore_tasks(&image, Vec::new())?;
            Ok(agent)
        };

        // No call, one call, and both calls are made.
        for calls in 0..=2 {
            let mut agent = restore()?;
            for _ in 0..calls {
                agent.start("wait", 0, 0)?;
            }
            assert!(!agent.is_idle());
            let refusal = agent.refusal();
            assert!(refusal.contains("restored task"), "{refusal}");
            refuse(&mut agent);
        }

        // The event loop stops before it lets the tasks continue.
        let mut agent = restore()?;
        agent.start("wait", 0, 0)?;
        let f: Export = agent.instance.get_typed_func(&mut agent.store, "wait")?;
        agent
            .store
            .run_concurrent(async |accessor| {
                accessor.with(|store| f.start_call_concurrent(store, (0, 0)).map(drop))
            })
            .await??;
        refuse(&mut agent);

        // A concurrent call runs after the tasks wait again. Synchronous calls
        // work again then.
        let mut agent = restore()?;
        agent.start("wait", 0, 0)?;
        agent.start("wait", 0, 0)?;
        let peek = agent.start("peek", 0, 0)?;
        assert_eq!(agent.finish(peek).await?, 5);
        let again = agent.capture()?;
        assert_eq!(again.handles, image.handles);
        assert_eq!(again.tasks, image.tasks);
        assert_eq!(call(&mut agent, "peek")?, 5);
        let error = call(&mut agent, "swap").unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&Trap::WaitableSetDropHasWaiters));
        Ok(())
    }

    /// The task of a later call gets the ids of the exited task.
    #[tokio::test]
    async fn calls_and_reads_of_an_exited_task_are_refused() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        for (export, expected) in [
            ("park", "was made by a task that has exited"),
            ("leave-read", "is read by a task that has exited"),
        ] {
            let mut agent = Agent::new(&component).await?;
            let call = agent.start(export, 50, 0)?;
            agent.settle().await?;
            agent.capture()?;
            agent.complete(50, 6).await?;
            assert_eq!(agent.finish(call).await?, 6);
            let call = agent.start("run", 1, 1)?;
            agent.settle().await?;
            let refusal = agent.refusal();
            assert!(refusal.contains(expected), "{export}: {refusal}");
            agent.complete(10, 3).await?;
            assert_eq!(agent.finish(call).await?, 3);
        }
        Ok(())
    }

    /// The runtime wakes one of them by its id, which a restore does not keep.
    #[tokio::test]
    async fn two_tasks_that_wait_on_one_set_are_refused() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("run", 1, 1)?;
        agent.start("share", 0, 0)?;
        agent.settle().await?;
        let refusal = agent.refusal();
        assert!(refusal.starts_with("2 tasks wait on"), "{refusal}");
        Ok(())
    }

    #[tokio::test]
    async fn undelivered_events_are_refused() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        for (in_set, expected) in [(1, "waitable set"), (0, "handle")] {
            let mut agent = Agent::new(&component).await?;
            agent.start("park", 50, in_set)?;
            agent.settle().await?;
            agent.capture()?;
            agent.complete(51, 1).await?;
            let refusal = agent.refusal();
            assert!(
                refusal.starts_with(expected) && refusal.contains("undelivered event"),
                "{refusal}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_host_call_is_refused() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = Agent::new(&component).await?;
        let call = agent.start("park", 50, 2)?;
        agent.settle().await?;
        let refusal = agent.refusal();
        assert!(refusal.contains("is cancelled"), "{refusal}");
        agent.complete(50, 6).await?;
        assert_eq!(agent.finish(call).await?, 6);
        Ok(())
    }

    #[tokio::test]
    async fn state_that_an_image_would_lose_is_refused() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        for (export, expected) in [
            ("early", "has not taken the result"),
            ("block", "do_not_enter"),
            ("stream", "is in the host"),
            ("future", "is in the host"),
        ] {
            let mut agent = Agent::new(&component).await?;
            let call = agent.start(export, 50, 0)?;
            agent.settle().await?;
            let refusal = agent.refusal();
            assert!(refusal.contains(expected), "{export}: {refusal}");
            // The refused store goes on.
            agent.complete(50, 6).await?;
            let result = agent.finish(call).await?;
            assert_eq!(result, if export == "early" { 7 } else { 6 }, "{export}");
        }
        Ok(())
    }

    fn returned(image: &Image) -> Vec<bool> {
        image.tasks.tasks.iter().map(|task| task.returned).collect()
    }

    impl Agent {
        /// Checks that `call` completes and says that its task had returned.
        async fn finish_returned(&mut self, call: Running) {
            let error = self.finish(call).await.unwrap_err();
            assert!(error.is::<TaskAlreadyReturned>(), "{error:?}");
        }
    }

    /// Takes the result of a call whose task goes on until it waits.
    async fn waiting_after_return(
        component: &Component,
        name: &str,
        id: u32,
        n: u32,
    ) -> Result<Agent> {
        let mut agent = Agent::new(component).await?;
        let call = agent.start(name, id, n)?;
        assert_eq!(agent.finish(call).await?, 7);
        agent.settle().await?;
        Ok(agent)
    }

    #[tokio::test]
    async fn a_task_that_has_returned_goes_on() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = waiting_after_return(&component, "early", 50, 3).await?;
        let image = agent.capture()?;
        assert_eq!(returned(&image), [true]);

        let mut copy = Agent::restore(&component, &image, &[50]).await?;
        let call = copy.start("early", 0, 0)?;
        copy.finish_returned(call).await;
        copy.settle().await?;
        assert_eq!(copy.host.ids(), [50]);
        let again = copy.capture()?;
        assert_eq!(again.tasks, image.tasks);
        assert_eq!(again.handles, image.handles);
        // The task makes its next host call, and is captured with that.
        copy.complete(50, 0).await?;
        assert_eq!(copy.host.ids(), [50, 51]);
        let next = copy.capture()?;
        assert_eq!(returned(&next), [true]);

        let mut last = Agent::restore(&component, &next, &[51]).await?;
        let call = last.start("early", 0, 0)?;
        last.finish_returned(call).await;
        for mut agent in [agent, copy, last] {
            if agent.host.ids() == [50] {
                agent.complete(50, 0).await?;
            }
            agent.settle().await?;
            assert!(!agent.is_idle());
            agent.host.complete(51, 0);
            // A drain waits for the task to exit.
            agent.store.run_concurrent_and_drain(async |_| {}).await?;
            assert!(agent.is_idle());
        }
        Ok(())
    }

    /// `hold` has backpressure, which must hold back the new call only.
    #[tokio::test]
    async fn only_some_tasks_have_returned() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        for other in ["run", "hold"] {
            for early_first in [true, false] {
                let what = format!("{other} {early_first}");
                let mut agent = waiting_after_return(&component, "early", 50, 0).await?;
                // Another export can start while the task goes on.
                agent.start(other, 1, 1)?;
                agent.settle().await?;
                let (image, order) = if early_first {
                    (agent.capture()?, ["early", other])
                } else {
                    (agent.capture_reversed()?, [other, "early"])
                };
                assert_eq!(returned(&image), [early_first, !early_first], "{what}");

                let mut agent = Agent::restore(&component, &image, &[50, 10]).await?;
                let mut calls = HashMap::new();
                for name in order {
                    calls.insert(name, agent.start(name, 0, 0)?);
                }
                let new = agent.start("run", 3, 1)?;
                agent.finish_returned(calls.remove("early").unwrap()).await;
                agent.settle().await?;
                let mut ids = agent.host.ids();
                ids.sort();
                let expected: &[u32] = if other == "run" {
                    &[10, 30, 50]
                } else {
                    &[10, 50]
                };
                assert_eq!(ids, expected, "{what}");
                agent.complete(10, 4).await?;
                assert_eq!(agent.finish(calls.remove(other).unwrap()).await?, 4);
                agent.settle().await?;
                agent.complete(30, 5).await?;
                assert_eq!(agent.finish(new).await?, 5, "{what}");
                assert!(!agent.is_idle(), "{what}");
                agent.complete(50, 0).await?;
                assert!(agent.is_idle(), "{what}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_result_that_the_embedder_has_not_taken_is_refused() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        for dropped in [false, true] {
            let mut agent = Agent::new(&component).await?;
            let call = agent.start("early", 50, 0)?;
            agent.settle().await?;
            assert!(agent.refusal().contains("has not taken the result"));
            if dropped {
                drop(call);
            } else {
                assert_eq!(agent.finish(call).await?, 7);
            }
            let image = agent.capture()?;

            // The same holds for the error after a restore.
            let mut agent = Agent::restore(&component, &image, &[50]).await?;
            let call = agent.start("early", 0, 0)?;
            agent.settle().await?;
            assert!(agent.refusal().contains("has not taken the result"));
            if dropped {
                drop(call);
            } else {
                agent.finish_returned(call).await;
            }
            assert_eq!(agent.capture()?.tasks, image.tasks);
            agent.complete(50, 0).await?;
            assert!(agent.is_idle());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_restored_task_cannot_return_again() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        for (mode, trap) in [
            (1, Trap::TaskCancelOrReturnTwice),
            (2, Trap::TaskCancelNotCancelled),
        ] {
            let mut agent = waiting_after_return(&component, "early", 50, mode).await?;
            let image = agent.capture()?;
            let mut copy = Agent::restore(&component, &image, &[50]).await?;
            let call = copy.start("early", 0, 0)?;
            copy.finish_returned(call).await;
            for mut agent in [agent, copy] {
                agent.settle().await?;
                let error = agent.complete(50, 0).await.unwrap_err();
                assert_eq!(error.downcast_ref(), Some(&trap));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn every_kind_of_call_continues_a_task_that_has_returned() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = waiting_after_return(&component, "early", 50, 0).await?;
        let image = agent.capture()?;
        for kind in ["spawned", "dropped", "async", "untyped", "untyped async"] {
            let mut agent = Agent::restore(&component, &image, &[50]).await?;
            let f: Export = agent.instance.get_typed_func(&mut agent.store, "early")?;
            let args = [Val::U32(0), Val::U32(0)];
            let mut results = [Val::U32(0)];
            let result = match kind {
                "spawned" => {
                    let (tx, rx) = oneshot::channel();
                    agent.store.spawn(async move |accessor: &Accessor<()>| {
                        let result = f.call_concurrent(accessor, (0, 0)).await;
                        _ = tx.send(result.map(drop));
                        Ok(())
                    })?;
                    agent.settle().await?;
                    Some(rx.await?)
                }
                "dropped" => {
                    drop(agent.start("early", 0, 0)?);
                    None
                }
                "async" => Some(f.call_async(&mut agent.store, (0, 0)).await.map(drop)),
                "untyped" => Some(
                    agent
                        .store
                        .run_concurrent(async |accessor| {
                            f.func()
                                .call_concurrent(accessor, &args, &mut results)
                                .await
                        })
                        .await?,
                ),
                _ => Some(
                    f.func()
                        .call_async(&mut agent.store, &args, &mut results)
                        .await,
                ),
            };
            if let Some(result) = result {
                let error = result.expect_err(kind);
                assert!(error.is::<TaskAlreadyReturned>(), "{kind}: {error:?}");
            }
            agent.settle().await?;
            assert_eq!(agent.host.ids(), [50], "{kind}");
            assert_eq!(agent.capture()?.tasks, image.tasks, "{kind}");
            agent.complete(50, 0).await?;
            assert!(agent.is_idle(), "{kind}");
        }
        Ok(())
    }

    #[cfg(feature = "task-group-hook")]
    #[tokio::test]
    async fn the_task_group_of_a_task_that_has_returned_ends_with_it() -> Result<()> {
        struct Finished(Arc<Mutex<Vec<TaskGroupId>>>);

        impl wasmtime::component::TaskGroupHook for Finished {
            fn handle_start(&mut self, _: TaskGroupId) -> Result<()> {
                Ok(())
            }
            fn handle_enter(&mut self, _: TaskGroupId) -> Result<()> {
                Ok(())
            }
            fn handle_exit(&mut self, _: TaskGroupId) -> Result<()> {
                Ok(())
            }
            fn handle_finish(&mut self, id: TaskGroupId) -> Result<()> {
                self.0.lock().unwrap().push(id);
                Ok(())
            }
        }

        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = waiting_after_return(&component, "early", 50, 0).await?;
        let image = agent.capture()?;
        let mut agent = Agent::restore(&component, &image, &[50]).await?;
        let finished = Arc::new(Mutex::new(Vec::new()));
        agent.store.task_group_hook(Finished(finished.clone()));
        let call = agent.start("early", 0, 0)?;
        let group = call.1.group();
        agent.finish_returned(call).await;
        agent.settle().await?;
        assert_eq!(*finished.lock().unwrap(), []);
        agent.complete(50, 0).await?;
        assert_eq!(*finished.lock().unwrap(), [group]);
        Ok(())
    }

    /// The exports return at once and go on. Only one runs in a store.
    ///
    /// * `body(id, m)` returns a stream and writes the bytes 1 to 3 into it, at
    ///   once (`m` = 0) or after host call `id` (`m` = 1).
    /// * `later(id, _)` returns 7, waits for the value of future `id`, and then
    ///   for the host call that has the value as its number.
    const RETURNED: &str = r#"
(component
  (type $bytes (stream u8))
  (type $value (future u32))
  (import "call" (func $call async (param "id" u32) (result u32)))
  (import "value" (func $value-of (param "id" u32) (result $value)))
  (core module $memory (memory (export "mem") 1))
  (core instance $memory (instantiate $memory))
  (core func $call (canon lower (func $call) async (memory (core memory $memory "mem"))))
  (core func $value-of (canon lower (func $value-of)))
  (core func $return (canon task.return (result u32)))
  (core func $return-body (canon task.return (result $bytes)))
  (core func $set.new (canon waitable-set.new))
  (core func $set.drop (canon waitable-set.drop))
  (core func $join (canon waitable.join))
  (core func $subtask.drop (canon subtask.drop))
  (core func $s.new (canon stream.new $bytes))
  (core func $s.write (canon stream.write $bytes async (memory (core memory $memory "mem"))))
  (core func $s.drop-w (canon stream.drop-writable $bytes))
  (core func $f.read (canon future.read $value async (memory (core memory $memory "mem"))))
  (core func $f.drop-r (canon future.drop-readable $value))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "call" (func $call (param i32 i32) (result i32)))
    (import "" "value" (func $value (param i32) (result i32)))
    (import "" "return" (func $return (param i32)))
    (import "" "return-body" (func $return-body (param i32)))
    (import "" "set.new" (func $set.new (result i32)))
    (import "" "set.drop" (func $set.drop (param i32)))
    (import "" "join" (func $join (param i32 i32)))
    (import "" "subtask.drop" (func $subtask.drop (param i32)))
    (import "" "s.new" (func $s.new (result i64)))
    (import "" "s.write" (func $s.write (param i32 i32 i32) (result i32)))
    (import "" "s.drop-w" (func $s.drop-w (param i32)))
    (import "" "f.read" (func $f.read (param i32 i32) (result i32)))
    (import "" "f.drop-r" (func $f.drop-r (param i32)))

    ;; Addresses: 0 is the waitable set, 4 the writable end, 16 the result of a
    ;; host call, 24 the value of the future, and 32 has the bytes to write.
    (func $wait (result i32)
      (i32.or (i32.shl (i32.load (i32.const 0)) (i32.const 4)) (i32.const 2)))
    (func $wait-call (param $id i32) (result i32)
      (local $status i32)
      (local.set $status (call $call (local.get $id) (i32.const 16)))
      (if (i32.ne (i32.and (local.get $status) (i32.const 15)) (i32.const 1))
        (then unreachable))
      (call $join (i32.shr_u (local.get $status) (i32.const 4)) (i32.load (i32.const 0)))
      (call $wait))
    (func $exit (result i32)
      (call $set.drop (i32.load (i32.const 0)))
      (i32.const 0))
    (func $blocked (param $end i32) (param $code i32) (result i32)
      (if (i32.ne (local.get $code) (i32.const -1)) (then unreachable))
      (call $join (local.get $end) (i32.load (i32.const 0)))
      (call $wait))
    (func $write (result i32)
      (call $blocked
        (i32.load (i32.const 4))
        (call $s.write (i32.load (i32.const 4)) (i32.const 32) (i32.const 3))))

    (func (export "body") (param $id i32) (param $after-call i32) (result i32)
      (local $ends i64)
      (local.set $ends (call $s.new))
      (i32.store (i32.const 0) (call $set.new))
      (i32.store (i32.const 4)
        (i32.wrap_i64 (i64.shr_u (local.get $ends) (i64.const 32))))
      (i32.store (i32.const 32) (i32.const 0x030201))
      (call $return-body (i32.wrap_i64 (local.get $ends)))
      (if (local.get $after-call)
        (then (return (call $wait-call (local.get $id)))))
      (call $write))
    (func (export "body-cb") (param $event i32) (param $h i32) (param $code i32) (result i32)
      (if (i32.eq (local.get $event) (i32.const 1))
        (then
          (call $subtask.drop (local.get $h))
          (return (call $write))))
      (if (i32.or
            (i32.ne (local.get $event) (i32.const 3))
            (i32.ne (local.get $code) (i32.const 48)))
        (then unreachable))
      (call $s.drop-w (local.get $h))
      (call $exit))

    (func (export "later") (param $id i32) (param i32) (result i32)
      (local $f i32)
      (call $return (i32.const 7))
      (i32.store (i32.const 0) (call $set.new))
      (local.set $f (call $value (local.get $id)))
      (call $blocked (local.get $f) (call $f.read (local.get $f) (i32.const 24))))
    (func (export "later-cb") (param $event i32) (param $h i32) (param i32) (result i32)
      (if (i32.eq (local.get $event) (i32.const 1))
        (then
          (call $subtask.drop (local.get $h))
          (return (call $exit))))
      (call $f.drop-r (local.get $h))
      (call $wait-call (i32.load (i32.const 24)))))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $memory "mem"))
    (export "call" (func $call))
    (export "value" (func $value-of))
    (export "return" (func $return))
    (export "return-body" (func $return-body))
    (export "set.new" (func $set.new))
    (export "set.drop" (func $set.drop))
    (export "join" (func $join))
    (export "subtask.drop" (func $subtask.drop))
    (export "s.new" (func $s.new))
    (export "s.write" (func $s.write))
    (export "s.drop-w" (func $s.drop-w))
    (export "f.read" (func $f.read))
    (export "f.drop-r" (func $f.drop-r))))))
  (func (export "body") async (param "id" u32) (param "n" u32) (result $bytes)
    (canon lift (core func $i "body") async (callback (core func $i "body-cb"))))
  (func (export "later") async (param "id" u32) (param "n" u32) (result u32)
    (canon lift (core func $i "later") async (callback (core func $i "later-cb")))))
"#;

    /// Calls `body` and returns the stream or the error that it gives.
    async fn body(agent: &mut Agent, id: u32, n: u32) -> Result<StreamReader<u8>> {
        let f = agent
            .instance
            .get_typed_func::<(u32, u32), (StreamReader<u8>,)>(&mut agent.store, "body")?;
        let run = agent
            .store
            .run_concurrent(async |accessor| f.call_concurrent(accessor, (id, n)).await);
        Ok(run.await??.0)
    }

    #[tokio::test]
    async fn a_task_writes_the_stream_that_it_has_returned() -> Result<()> {
        let component = Component::new(&engine()?, RETURNED)?;
        // From 50 the host intercepts the writes.
        for id in [1, 51] {
            for after_call in [0, 1] {
                let mut agent = Agent::new(&component).await?;
                let reader = body(&mut agent, id, after_call).await?;
                let ends = agent.host.2.clone();
                ends.sink(agent.store.as_context_mut(), id, reader)?;
                agent.settle().await?;
                let image = agent.capture()?;
                assert_eq!(returned(&image), [true]);
                assert_eq!(image.locals.host_ends, [Some(id.into())]);
                let HostEndState::Writable { pending } = image.tasks.host_ends[0].state else {
                    bail!("not a writable end");
                };
                assert_eq!(pending.is_some(), after_call == 0);

                let calls = if after_call == 1 { vec![id] } else { vec![] };
                let mut copy = Agent::restore(&component, &image, &calls).await?;
                let error = body(&mut copy, 0, 0).await.err().unwrap();
                assert!(error.is::<TaskAlreadyReturned>(), "{error:?}");
                copy.settle().await?;
                assert_eq!(copy.capture()?.tasks, image.tasks);
                for mut agent in [agent, copy] {
                    if after_call == 1 {
                        agent.complete(id, 0).await?;
                    }
                    let ends = agent.host.2.clone();
                    assert_eq!(ends.written(), []);
                    ends.open(id);
                    agent.settle().await?;
                    assert_eq!(ends.written(), [(id, 1), (id, 2), (id, 3)]);
                    assert!(agent.is_idle());
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_task_that_has_returned_waits_for_a_future() -> Result<()> {
        let component = Component::new(&engine()?, RETURNED)?;
        let mut agent = waiting_after_return(&component, "later", 1, 0).await?;
        let image = agent.capture()?;
        assert_eq!(returned(&image), [true]);
        assert_eq!(image.locals.host_ends, [Some(1)]);
        let mut copy = Agent::restore(&component, &image, &[]).await?;
        let call = copy.start("later", 0, 0)?;
        copy.finish_returned(call).await;
        copy.settle().await?;
        assert_eq!(copy.capture()?.tasks, image.tasks);
        for mut agent in [agent, copy] {
            agent.host.2.resolve(1, 33);
            agent.settle().await?;
            assert_eq!(agent.host.ids(), [33]);
            agent.complete(33, 0).await?;
            assert!(agent.is_idle());
        }
        Ok(())
    }

    /// Each export but `drop` opens the resource `rep`, keeps its handle at
    /// address 0, and makes calls that borrow it. A handle of another type is
    /// at address 8.
    ///
    /// * `get(rep, _)` makes one call.
    /// * `both(rep, _)` makes one call that also borrows the resource `rep + 1`,
    ///   whose handle is at address 4.
    /// * `same(rep, _)` makes one call that borrows the handle twice.
    /// * `twice(rep, _)` makes two calls.
    /// * `late(rep, _)` returns 7 at once and then makes one call.
    /// * `cancel(rep, id)` waits for host call `id`, cancels a call that borrows
    ///   the handle, drops the handle, and returns the status of the
    ///   cancellation.
    /// * `leave(rep, id)` waits for host call `id` and returns while a call that
    ///   borrows the handle is pending.
    /// * `forward(r, rep)` makes one call that borrows the handle and its
    ///   argument `r`, and drops `r`. Before that, it lends `r` to a call that
    ///   returns at once.
    /// * `look(r, rep)` lends its argument `r` to a call that returns at once,
    ///   drops `r`, and then is `get(rep, _)`.
    /// * `drop(address, _)` drops the handle at `address`.
    /// * `fill(n, _)` opens `n` more resources.
    ///
    /// The first four, `forward` and `look` return 10 times the result of the
    /// first call plus the one of the second.
    const BORROWS: &str = r#"
(component $borrows
  (import "call" (func $call async (param "id" u32) (result u32)))
  (import "r" (type $r (sub resource)))
  (import "q" (type $q (sub resource)))
  (import "open" (func $open (param "rep" u32) (result (own $r))))
  (import "open-q" (func $open-q (result (own $q))))
  (import "look" (func $look (param "r" (borrow $r))))
  (import "get" (func $get async (param "r" (borrow $r)) (result u32)))
  (import "both" (func $both async (param "a" (borrow $r)) (param "b" (borrow $r)) (result u32)))
  (core module $memory (memory (export "mem") 1))
  (core instance $memory (instantiate $memory))
  (core func $call (canon lower (func $call) async (memory (core memory $memory "mem"))))
  (core func $get (canon lower (func $get) async (memory (core memory $memory "mem"))))
  (core func $both (canon lower (func $both) async (memory (core memory $memory "mem"))))
  (core func $open (canon lower (func $open)))
  (core func $open-q (canon lower (func $open-q)))
  (core func $look (canon lower (func $look)))
  (core func $drop (canon resource.drop $r))
  (core func $return (canon task.return (result u32)))
  (core func $set.new (canon waitable-set.new))
  (core func $set.drop (canon waitable-set.drop))
  (core func $join (canon waitable.join))
  (core func $subtask.drop (canon subtask.drop))
  (core func $subtask.cancel (canon subtask.cancel))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "call" (func $call (param i32 i32) (result i32)))
    (import "" "get" (func $get (param i32 i32) (result i32)))
    (import "" "both" (func $both (param i32 i32 i32) (result i32)))
    (import "" "open" (func $open (param i32) (result i32)))
    (import "" "open-q" (func $open-q (result i32)))
    (import "" "look" (func $look (param i32)))
    (import "" "drop" (func $drop (param i32)))
    (import "" "return" (func $return (param i32)))
    (import "" "set.new" (func $set.new (result i32)))
    (import "" "set.drop" (func $set.drop (param i32)))
    (import "" "join" (func $join (param i32 i32)))
    (import "" "subtask.drop" (func $subtask.drop (param i32)))
    (import "" "subtask.cancel" (func $subtask.cancel (param i32) (result i32)))

    ;; Addresses from 12: the set, the number of pending calls, the subtask to
    ;; cancel, and the two results.
    (func $init (param $rep i32) (result i32)
      (i32.store (i32.const 0) (call $open (local.get $rep)))
      (i32.store (i32.const 8) (call $open-q))
      (i32.store (i32.const 12) (call $set.new))
      (i32.load (i32.const 0)))
    (func $subtask (param $status i32) (result i32)
      (if (i32.ne (i32.and (local.get $status) (i32.const 15)) (i32.const 1))
        (then unreachable))
      (i32.shr_u (local.get $status) (i32.const 4)))
    ;; Waits for the call with `status` too.
    (func $wait (param $status i32) (result i32)
      (call $join (call $subtask (local.get $status)) (i32.load (i32.const 12)))
      (i32.store (i32.const 16) (i32.add (i32.load (i32.const 16)) (i32.const 1)))
      (i32.or (i32.shl (i32.load (i32.const 12)) (i32.const 4)) (i32.const 2)))

    (func (export "get") (param i32 i32) (result i32)
      (call $wait (call $get (call $init (local.get 0)) (i32.const 24))))
    (func (export "both") (param i32 i32) (result i32)
      (drop (call $init (local.get 0)))
      (i32.store (i32.const 4) (call $open (i32.add (local.get 0) (i32.const 1))))
      (call $wait
        (call $both (i32.load (i32.const 0)) (i32.load (i32.const 4)) (i32.const 24))))
    (func (export "same") (param i32 i32) (result i32)
      (drop (call $init (local.get 0)))
      (call $wait
        (call $both (i32.load (i32.const 0)) (i32.load (i32.const 0)) (i32.const 24))))
    (func (export "twice") (param i32 i32) (result i32)
      (drop (call $wait (call $get (call $init (local.get 0)) (i32.const 24))))
      (call $wait (call $get (i32.load (i32.const 0)) (i32.const 28))))
    (func (export "wait-cb") (param i32 i32 i32) (result i32)
      (call $subtask.drop (local.get 1))
      (i32.store (i32.const 16) (i32.sub (i32.load (i32.const 16)) (i32.const 1)))
      (if (i32.load (i32.const 16))
        (then
          (return (i32.or (i32.shl (i32.load (i32.const 12)) (i32.const 4)) (i32.const 2)))))
      (call $set.drop (i32.load (i32.const 12)))
      (call $return
        (i32.add
          (i32.mul (i32.load (i32.const 24)) (i32.const 10))
          (i32.load (i32.const 28))))
      (i32.const 0))

    (func (export "late") (param i32 i32) (result i32)
      (call $return (i32.const 7))
      (call $wait (call $get (call $init (local.get 0)) (i32.const 24))))
    (func (export "late-cb") (param i32 i32 i32) (result i32)
      (call $subtask.drop (local.get 1))
      (call $set.drop (i32.load (i32.const 12)))
      (i32.const 0))

    (func (export "cancel") (param i32 i32) (result i32)
      (i32.store (i32.const 20)
        (call $subtask (call $get (call $init (local.get 0)) (i32.const 24))))
      (call $wait (call $call (local.get 1) (i32.const 28))))
    (func (export "cancel-cb") (param i32 i32 i32) (result i32)
      (local $status i32)
      (local.set $status (call $subtask.cancel (i32.load (i32.const 20))))
      (call $drop (i32.load (i32.const 0)))
      (call $subtask.drop (i32.load (i32.const 20)))
      (call $subtask.drop (local.get 1))
      (call $set.drop (i32.load (i32.const 12)))
      (call $return (local.get $status))
      (i32.const 0))

    (func (export "forward") (param $r i32) (param $rep i32) (result i32)
      (local $status i32)
      (call $look (local.get $r))
      (local.set $status
        (call $both (call $init (local.get $rep)) (local.get $r) (i32.const 24)))
      (call $drop (local.get $r))
      (call $wait (local.get $status)))
    (func (export "look") (param $r i32) (param $rep i32) (result i32)
      (call $look (local.get $r))
      (call $drop (local.get $r))
      (call $wait (call $get (call $init (local.get $rep)) (i32.const 24))))
    (func (export "fill") (param i32 i32) (result i32)
      (loop $again
        (if (local.get 0)
          (then
            (drop (call $open (i32.const 0)))
            (local.set 0 (i32.sub (local.get 0) (i32.const 1)))
            (br $again))))
      (call $return (i32.const 1))
      (i32.const 0))

    (func (export "leave") (param i32 i32) (result i32)
      (drop (call $subtask (call $get (call $init (local.get 0)) (i32.const 24))))
      (call $wait (call $call (local.get 1) (i32.const 28))))
    (func (export "leave-cb") (param i32 i32 i32) (result i32)
      (call $return (i32.const 1))
      (i32.const 0))
    (func (export "drop") (param i32 i32) (result i32)
      (call $drop (i32.load (local.get 0)))
      (call $return (i32.const 1))
      (i32.const 0)))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $memory "mem"))
    (export "call" (func $call))
    (export "get" (func $get))
    (export "both" (func $both))
    (export "open" (func $open))
    (export "open-q" (func $open-q))
    (export "look" (func $look))
    (export "drop" (func $drop))
    (export "return" (func $return))
    (export "set.new" (func $set.new))
    (export "set.drop" (func $set.drop))
    (export "join" (func $join))
    (export "subtask.drop" (func $subtask.drop))
    (export "subtask.cancel" (func $subtask.cancel))))))
  (type $f (func async (param "id" u32) (param "n" u32) (result u32)))
  (func (export "get") (type $f)
    (canon lift (core func $i "get") async (callback (core func $i "wait-cb"))))
  (func (export "both") (type $f)
    (canon lift (core func $i "both") async (callback (core func $i "wait-cb"))))
  (func (export "same") (type $f)
    (canon lift (core func $i "same") async (callback (core func $i "wait-cb"))))
  (func (export "twice") (type $f)
    (canon lift (core func $i "twice") async (callback (core func $i "wait-cb"))))
  (func (export "late") (type $f)
    (canon lift (core func $i "late") async (callback (core func $i "late-cb"))))
  (func (export "cancel") (type $f)
    (canon lift (core func $i "cancel") async (callback (core func $i "cancel-cb"))))
  (func (export "leave") (type $f)
    (canon lift (core func $i "leave") async (callback (core func $i "leave-cb"))))
  (func (export "forward") async (param "r" (borrow $r)) (param "rep" u32) (result u32)
    (canon lift (core func $i "forward") async (callback (core func $i "wait-cb"))))
  (func (export "look") async (param "r" (borrow $r)) (param "rep" u32) (result u32)
    (canon lift (core func $i "look") async (callback (core func $i "wait-cb"))))
  (func (export "fill") (type $f)
    (canon lift (core func $i "fill") async (callback (core func $i "wait-cb"))))
  (func (export "drop") (type $f)
    (canon lift (core func $i "drop") async (callback (core func $i "wait-cb")))))
"#;

    /// The word at `address` in the memory of [`BORROWS`].
    fn word(image: &Image, address: usize) -> u32 {
        let mut memories = image.core.iter().flat_map(|core| &core.memories);
        let bytes = &memories.next().unwrap().1;
        u32::from_le_bytes(bytes[address..][..4].try_into().unwrap())
    }

    /// Restores an image of [`BORROWS`] with resources whose representations
    /// are higher by `offset`, and calls with the ids 0, 1, and so on.
    async fn restore_borrows(component: &Component, image: &Image, offset: u32) -> Result<Agent> {
        let mut agent = Agent::new(component).await?;
        super::restore(&mut agent.store, &agent.instance, &image.core, Mode::Cow)?;
        agent
            .instance
            .restore_handle_tables(&mut agent.store, &image.handles, |handle| {
                Ok(handle.rep + offset)
            })?;
        let calls = (0..).zip(&image.tasks.calls);
        let calls = calls.map(|(id, call)| agent.reissue(call, id)).collect();
        agent.restore_tasks(image, calls)?;
        Ok(agent)
    }

    #[tokio::test]
    async fn a_restored_call_borrows_its_handles_until_it_completes() -> Result<()> {
        let component = Component::new(&engine()?, BORROWS)?;
        // The addresses of the handles that each call borrows, and the result.
        let cases: [(&str, &[&[usize]], u32); 4] = [
            ("get", &[&[0]], 30),
            ("both", &[&[0, 4]], 30),
            ("same", &[&[0, 0]], 30),
            ("twice", &[&[0], &[0]], 34),
        ];
        for (export, borrows, result) in cases {
            let mut agent = Agent::new(&component).await?;
            let original = agent.start(export, 7, 0)?;
            agent.settle().await?;
            let image = agent.capture()?;
            let lends: Vec<Vec<u32>> = image.tasks.calls.iter().map(handles).collect();
            let expected: Vec<Vec<u32>> = borrows
                .iter()
                .map(|call| call.iter().map(|a| word(&image, *a)).collect())
                .collect();
            assert_eq!(lends, expected, "{export}");

            // The captured store goes on.
            for value in 3..3 + borrows.len() as u32 {
                agent.complete(7, value).await?;
            }
            assert_eq!(agent.finish(original).await?, result, "{export}");
            let drop = agent.start("drop", 0, 0)?;
            agent.finish(drop).await?;
            assert_eq!(*agent.host.1.lock().unwrap(), [7], "{export}");

            let mut copy = restore_borrows(&component, &image, 0).await?;
            copy.start(export, 0, 0)?;
            copy.settle().await?;
            let again = copy.capture()?;
            assert_eq!(again.handles, image.handles, "{export}");
            assert_eq!(again.tasks, image.tasks, "{export}");

            // A second generation, too, keeps the handle until the last call
            // that borrows it has completed.
            for image in [&image, &again] {
                for address in [0, 4] {
                    if !borrows[0].contains(&address) {
                        continue;
                    }
                    for completed in 0..=borrows.len() as u32 {
                        let mut agent = restore_borrows(&component, image, 100).await?;
                        let call = agent.start(export, 0, 0)?;
                        agent.settle().await?;
                        for id in 0..completed {
                            agent.complete(id, 3 + id).await?;
                        }
                        let drop = agent.start("drop", address as u32, 0)?;
                        let dropped = agent.host.1.clone();
                        if completed < borrows.len() as u32 {
                            let error = agent.settle().await.unwrap_err();
                            let error = format!("{error:#}");
                            assert!(error.contains("while borrowed"), "{export}: {error}");
                            assert!(dropped.lock().unwrap().is_empty(), "{export}");
                            continue;
                        }
                        agent.finish(drop).await?;
                        let rep = 107 + address as u32 / 4;
                        assert_eq!(*dropped.lock().unwrap(), [rep], "{export}");
                        assert_eq!(agent.finish(call).await?, result, "{export}");
                        // The other handles are not lent out either.
                        agent.instance.capture_handle_tables(&mut agent.store)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn handles(call: &CallImage) -> Vec<u32> {
        call.lends.iter().map(|lend| lend.handle).collect()
    }

    #[tokio::test]
    async fn a_call_of_a_task_that_has_returned_keeps_its_borrow() -> Result<()> {
        let component = Component::new(&engine()?, BORROWS)?;
        for completed in [false, true] {
            let agent = waiting_after_return(&component, "late", 7, 0).await?;
            // The store, the id of its call, and the resource.
            let mut agents = vec![(agent, 7, 7)];
            for _generation in 0..2 {
                let image = agents.last_mut().unwrap().0.capture()?;
                assert_eq!(returned(&image), [true]);
                assert_eq!(handles(&image.tasks.calls[0]), [word(&image, 0)]);
                let rep = agents.last().unwrap().2 + 100;
                let mut copy = restore_borrows(&component, &image, 100).await?;
                let call = copy.start("late", 0, 0)?;
                copy.finish_returned(call).await;
                copy.settle().await?;
                assert_eq!(copy.host.ids(), [0]);
                agents.push((copy, 0, rep));
            }
            for (mut agent, id, rep) in agents {
                if completed {
                    agent.complete(id, 3).await?;
                }
                let drop = agent.start("drop", 0, 0)?;
                let dropped = agent.host.1.clone();
                if completed {
                    agent.finish(drop).await?;
                    assert_eq!(*dropped.lock().unwrap(), [rep]);
                    agent.instance.capture_handle_tables(&mut agent.store)?;
                } else {
                    let error = format!("{:#}", agent.settle().await.unwrap_err());
                    assert!(error.contains("while borrowed"), "{error}");
                    assert!(dropped.lock().unwrap().is_empty());
                }
            }
        }
        Ok(())
    }

    /// The error would say that the task goes on.
    #[tokio::test]
    async fn a_failed_start_does_not_say_that_a_task_has_returned() -> Result<()> {
        let component = Component::new(&engine()?, BORROWS)?;
        let mut agent = waiting_after_return(&component, "late", 7, 0).await?;
        let image = agent.capture()?;
        let mut agent = Agent::without_tasks(&component, &image).await?;
        let host = agent.host.clone();
        let call = image.tasks.calls[0].reissue_concurrent(
            &mut agent.store,
            |_| bail!("no such call"),
            move |_: &Accessor<()>| Box::pin(host.call(0)),
        );
        agent.restore_tasks(&image, vec![call])?;
        let Running(f, call) = agent.start("late", 0, 0)?;
        let error = agent.settle().await.unwrap_err().to_string();
        assert!(error.contains("no such call"), "{error}");
        let result = agent
            .store
            .run_concurrent(async |accessor| {
                tokio::select! {
                    biased;
                    result = f.finish_call_concurrent(accessor, call) => Some(result),
                    () = tokio::task::yield_now() => None,
                }
            })
            .await?;
        assert!(result.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_restored_call_returns_its_borrows() -> Result<()> {
        const CANCELLED: u32 = 4;
        let component = Component::new(&engine()?, BORROWS)?;
        let mut agent = Agent::new(&component).await?;
        let original = agent.start("cancel", 7, 50)?;
        agent.settle().await?;
        let image = agent.capture()?;
        let mut copy = restore_borrows(&component, &image, 100).await?;
        let restored = copy.start("cancel", 0, 0)?;
        copy.settle().await?;
        for (mut agent, call, id, rep) in [(agent, original, 50, 7), (copy, restored, 1, 107)] {
            assert!(agent.host.1.lock().unwrap().is_empty());
            agent.complete(id, 0).await?;
            assert_eq!(agent.finish(call).await?, CANCELLED);
            assert_eq!(*agent.host.1.lock().unwrap(), [rep]);
            agent.instance.capture_handle_tables(&mut agent.store)?;
        }
        Ok(())
    }

    /// The task that borrowed the handle is gone, so no image can hold the call.
    #[tokio::test]
    async fn a_borrow_of_an_exited_task_is_refused() -> Result<()> {
        let component = Component::new(&engine()?, BORROWS)?;
        let mut agent = Agent::new(&component).await?;
        let call = agent.start("leave", 7, 50)?;
        agent.settle().await?;
        assert_eq!(handles(&agent.capture()?.tasks.calls[0]).len(), 1);
        agent.complete(50, 0).await?;
        assert_eq!(agent.finish(call).await?, 1);
        let refusal = agent.refusal();
        assert!(refusal.contains("a task that has exited"), "{refusal}");
        let idle = agent.instance.capture_handle_tables(&mut agent.store);
        assert!(idle.is_err());
        Ok(())
    }

    /// The host lent the second resource of the call to the guest, which has
    /// dropped its handle. Only the call itself still knows of that borrow.
    #[tokio::test]
    async fn a_call_that_forwards_a_borrow_is_refused() -> Result<()> {
        let component = Component::new(&engine()?, BORROWS)?;
        let mut agent = Agent::new(&component).await?;
        let forward = agent
            .instance
            .get_typed_func::<(Resource<HostR>, u32), (u32,)>(&mut agent.store, "forward")?;
        let call = forward.start_call_concurrent(&mut agent.store, (Resource::new_borrow(9), 7))?;
        agent.settle().await?;
        assert_eq!(agent.host.ids(), [7]);
        let refusal = agent.refusal();
        assert!(refusal.contains("through a borrow handle"), "{refusal}");

        // The refusal ends with the call.
        agent.complete(7, 3).await?;
        let result = agent
            .store
            .run_concurrent(async |accessor| forward.finish_call_concurrent(accessor, call).await)
            .await??;
        assert_eq!(result, (30,));
        agent.settle().await?;
        assert!(agent.is_idle());
        agent.start("get", 8, 0)?;
        agent.settle().await?;
        agent.capture()?;
        Ok(())
    }

    /// The call that got the borrow has ended, and the pending one borrows a
    /// handle of the guest only.
    #[tokio::test]
    async fn a_borrow_that_an_ended_call_forwarded_does_not_prevent_a_capture() -> Result<()> {
        let component = Component::new(&engine()?, BORROWS)?;
        let mut agent = Agent::new(&component).await?;
        let look = agent
            .instance
            .get_typed_func::<(Resource<HostR>, u32), (u32,)>(&mut agent.store, "look")?;
        let call = look.start_call_concurrent(&mut agent.store, (Resource::new_borrow(9), 7))?;
        agent.settle().await?;
        let image = agent.capture()?;
        assert_eq!(handles(&image.tasks.calls[0]), [word(&image, 0)]);
        agent.complete(7, 3).await?;
        let result = agent
            .store
            .run_concurrent(async |accessor| look.finish_call_concurrent(accessor, call).await)
            .await??;
        assert_eq!(result, (30,));
        Ok(())
    }

    /// Asserts that the store has room for exactly `free` more handles.
    async fn assert_free(mut agent: Agent, n: u32, free: u32) -> Result<()> {
        // The thread of the call has a handle too.
        let filled = match agent.start("fill", n, 0) {
            Ok(call) => agent.finish(call).await.map(drop),
            Err(error) => Err(error),
        };
        match filled {
            Ok(()) => assert!(
                n < free,
                "{n} resources fit, but only {free} handles are free"
            ),
            Err(error) => {
                let error = format!("{error:#}");
                assert!(error.contains("store handle limit exceeded"), "{error}");
                assert!(n >= free, "{n} resources do not fit in {free} free handles");
            }
        }
        Ok(())
    }

    /// A lend counts as a handle of the store.
    #[tokio::test]
    async fn a_restore_at_the_handle_limit_gives_back_exactly_its_lends() -> Result<()> {
        let component = Component::new(&engine()?, BORROWS)?;
        // The live handles of the image, and the free ones after the calls with
        // these ids have completed. Each task has a thread and a set, and
        // leaves its resources behind; `cancel` drops the one that it lent.
        let cases: [(&str, usize, &[(&[u32], u32)]); 3] = [
            // 3 resources, 1 call, 2 lends
            ("both", 3 + 2 + 1 + 2, &[(&[], 0), (&[0], 5)]),
            // 2 resources, 2 calls, 2 lends
            ("twice", 2 + 2 + 2 + 2, &[(&[], 0), (&[0], 2), (&[0, 1], 6)]),
            // 2 resources, 2 calls, 1 lend
            ("cancel", 2 + 2 + 2 + 1, &[(&[], 0), (&[1], 6)]),
        ];
        for (export, live, stages) in cases {
            let mut agent = Agent::new(&component).await?;
            agent.start(export, 7, 50)?;
            agent.settle().await?;
            let mut image = agent.capture()?;
            for _generation in 0..2 {
                let restore = async |limit| -> Result<Agent> {
                    let mut agent = Agent::without_tasks(&component, &image).await?;
                    agent.store.set_max_component_handles(limit);
                    let calls = (0..).zip(&image.tasks.calls);
                    let calls = calls.map(|(id, call)| agent.reissue(call, id)).collect();
                    agent.restore_tasks(&image, calls)?;
                    agent.start(export, 0, 0)?;
                    agent.settle().await?;
                    Ok(agent)
                };
                assert!(restore(live - 1).await.is_err(), "{export}");
                for (completed, free) in stages {
                    for n in [free.saturating_sub(1), *free] {
                        let mut agent = restore(live).await?;
                        for id in *completed {
                            agent.complete(*id, 1).await?;
                        }
                        assert_free(agent, n, *free).await?;
                    }
                }
                let again = restore(live).await?.capture()?;
                assert_eq!(again.handles, image.handles, "{export}");
                assert_eq!(again.tasks, image.tasks, "{export}");
                image = again;
            }
        }
        Ok(())
    }

    /// The first call is ready and has its lend when the second one cannot
    /// lend the handle.
    #[tokio::test]
    async fn a_failed_lend_poisons_the_store_before_the_guest_runs() -> Result<()> {
        let component = Component::new(&engine()?, BORROWS)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("twice", 7, 0)?;
        agent.settle().await?;
        let image = agent.capture()?;

        let mut agent = Agent::without_tasks(&component, &image).await?;
        let first = image.tasks.calls[0].reissue(&mut agent.store, ready(Ok((5u32,))));
        let host = agent.host.clone();
        let second = image.tasks.calls[1].reissue_concurrent(
            &mut agent.store,
            |mut store| {
                store.set_max_component_handles(1);
                Ok(())
            },
            move |_: &Accessor<()>| Box::pin(host.call(1)),
        );
        agent.restore_tasks(&image, vec![first, second])?;
        agent.start("twice", 0, 0)?;
        let error = format!("{:#}", agent.settle().await.unwrap_err());
        assert!(error.contains("cannot lend resource"), "{error}");
        assert!(agent.refusal().contains("poisoned"));
        assert!(agent.start("drop", 0, 0).is_err());
        assert!(agent.host.ids().is_empty());
        // A callback would have changed the number of pending calls.
        let memory = |state: &[super::CoreState]| {
            let mut memories = state.iter().flat_map(|core| core.memories.clone());
            memories.next().unwrap()
        };
        let now = capture(&mut agent.store, &agent.instance);
        assert!(memory(&now) == memory(&image.core));
        let dropped = agent.host.1.clone();
        drop(agent);
        assert!(dropped.lock().unwrap().is_empty());
        Ok(())
    }

    /// The end of a call that is ready at once gives back its own lend only.
    #[tokio::test]
    async fn a_ready_call_leaves_the_lend_of_a_pending_one() -> Result<()> {
        let component = Component::new(&engine()?, BORROWS)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("twice", 7, 0)?;
        agent.settle().await?;
        let image = agent.capture()?;
        for complete in [false, true] {
            let mut agent = Agent::without_tasks(&component, &image).await?;
            let calls = vec![
                image.tasks.calls[0].reissue(&mut agent.store, ready(Ok((5u32,)))),
                agent.reissue(&image.tasks.calls[1], 1),
            ];
            agent.restore_tasks(&image, calls)?;
            let call = agent.start("twice", 0, 0)?;
            agent.settle().await?;
            assert_eq!(agent.capture()?.tasks.calls.len(), 1, "the first has ended");
            if complete {
                agent.complete(1, 4).await?;
                assert_eq!(agent.finish(call).await?, 54);
            }
            agent.start("drop", 0, 0)?;
            let result = agent.settle().await;
            let dropped = agent.host.1.lock().unwrap().clone();
            if complete {
                result?;
                assert_eq!(dropped, [7]);
            } else {
                let error = format!("{:#}", result.unwrap_err());
                assert!(error.contains("while borrowed"), "{error}");
                assert!(dropped.is_empty());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn two_sub_instances_lend_the_same_handle_index() -> Result<()> {
        let with = r#"(with "call" (func $call)) (with "r" (type $r)) (with "q" (type $q))
    (with "open" (func $open)) (with "open-q" (func $open-q))
    (with "look" (func $look))
    (with "get" (func $get)) (with "both" (func $both))"#;
        let nested = format!(
            r#"
(component
  (import "call" (func $call async (param "id" u32) (result u32)))
  (import "r" (type $r (sub resource)))
  (import "q" (type $q (sub resource)))
  (import "open" (func $open (param "rep" u32) (result (own $r))))
  (import "open-q" (func $open-q (result (own $q))))
  (import "look" (func $look (param "r" (borrow $r))))
  (import "get" (func $get async (param "r" (borrow $r)) (result u32)))
  (import "both" (func $both async (param "a" (borrow $r)) (param "b" (borrow $r)) (result u32)))
  {BORROWS}
  (instance $a (instantiate $borrows {with}))
  (instance $b (instantiate $borrows {with}))
  (export "get-a" (func $a "get"))
  (export "get-b" (func $b "get"))
  (export "drop-a" (func $a "drop"))
  (export "drop-b" (func $b "drop")))
"#
        );
        let component = Component::new(&engine()?, nested)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("get-a", 7, 0)?;
        agent.start("get-b", 8, 0)?;
        agent.settle().await?;
        let image = agent.capture()?;
        let calls = &image.tasks.calls;
        assert_eq!(handles(&calls[0]), handles(&calls[1]));
        assert_ne!(calls[0].lends[0].table, calls[1].lends[0].table);

        // Only one of the calls completes, so only its handle can be dropped.
        for (done, pending, id) in [("a", "b", 0), ("b", "a", 1)] {
            let mut agent = Agent::restore(&component, &image, &[0, 1]).await?;
            agent.start("get-a", 0, 0)?;
            agent.start("get-b", 0, 0)?;
            agent.settle().await?;
            let again = agent.capture()?;
            assert_eq!(again.handles, image.handles);
            assert_eq!(again.tasks, image.tasks);
            agent.complete(id, 1).await?;
            let call = agent.start(&format!("drop-{done}"), 0, 0)?;
            agent.finish(call).await?;
            assert_eq!(*agent.host.1.lock().unwrap(), [7 + id]);
            agent.start(&format!("drop-{pending}"), 0, 0)?;
            let error = format!("{:#}", agent.settle().await.unwrap_err());
            assert!(error.contains("while borrowed"), "{error}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn wrong_borrows_are_refused_before_anything_changes() -> Result<()> {
        let component = Component::new(&engine()?, BORROWS)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("both", 7, 0)?;
        agent.settle().await?;
        let image = agent.capture()?;
        let call = &image.tasks.calls[0];
        let good = call.lends[1];
        let other = word(&image, 8);
        let HandleSlot::Own { table, .. } = image.handles.instances[0].slots[other as usize - 1]
        else {
            bail!("no handle of the other type");
        };
        assert_ne!(table, good.table);
        let lend = |handle, table| vec![call.lends[0], LendImage { handle, table }];
        let bad = [
            ("handle 0", lend(0, good.table)),
            ("a missing handle", lend(1000, good.table)),
            ("the highest handle", lend(u32::MAX, good.table)),
            ("a handle of another type", lend(other, good.table)),
            ("another type", lend(good.handle, table)),
            ("an unknown type", lend(good.handle, u32::MAX)),
            ("a free slot", lend(call.handle, good.table)),
            ("a waitable set", lend(call.set.unwrap(), good.table)),
            ("more than the store can lend", vec![good; 200_000]),
        ];
        for (what, lends) in bad {
            let mut agent = Agent::without_tasks(&component, &image).await?;
            let mut wrong = image.tasks.clone();
            wrong.calls[0].lends = lends;
            assert!(restore_tasks(&mut agent, &wrong).is_err(), "{what}");
            assert!(agent.is_idle(), "{what}");
            let handles = agent.instance.capture_handle_tables(&mut agent.store)?;
            assert_eq!(handles, image.handles, "{what}");
            restore_tasks(&mut agent, &image.tasks)?;
        }
        Ok(())
    }

    /// The guest calls `waitable-set.wait` without a callback, so its frames
    /// stay on a native stack.
    #[tokio::test]
    async fn a_wait_on_a_native_stack_is_refused() -> Result<()> {
        let component = Component::new(
            &engine()?,
            r#"
(component
  (import "call" (func $call async (param "id" u32) (result u32)))
  (core module $memory (memory (export "mem") 1))
  (core instance $memory (instantiate $memory))
  (core func $call (canon lower (func $call) async (memory (core memory $memory "mem"))))
  (core func $return (canon task.return (result u32)))
  (core func $set.new (canon waitable-set.new))
  (core func $join (canon waitable.join))
  (core func $wait (canon waitable-set.wait (memory (core memory $memory "mem"))))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "call" (func $call (param i32 i32) (result i32)))
    (import "" "return" (func $return (param i32)))
    (import "" "set.new" (func $set.new (result i32)))
    (import "" "join" (func $join (param i32 i32)))
    (import "" "wait" (func $wait (param i32 i32) (result i32)))
    (func (export "run") (param i32 i32)
      (local $set i32)
      (local.set $set (call $set.new))
      (call $join
        (i32.shr_u (call $call (local.get 0) (i32.const 16)) (i32.const 4))
        (local.get $set))
      (drop (call $wait (local.get $set) (i32.const 0)))
      (call $return (i32.load (i32.const 16)))))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $memory "mem"))
    (export "call" (func $call))
    (export "return" (func $return))
    (export "set.new" (func $set.new))
    (export "join" (func $join))
    (export "wait" (func $wait))))))
  (func (export "run") async (param "id" u32) (param "n" u32) (result u32)
    (canon lift (core func $i "run") async)))
"#,
        )?;
        let mut agent = Agent::new(&component).await?;
        let call = agent.start("run", 50, 0)?;
        agent.settle().await?;
        let refusal = agent.refusal();
        assert!(refusal.contains("native stack"), "{refusal}");
        agent.complete(50, 6).await?;
        assert_eq!(agent.finish(call).await?, 6);
        Ok(())
    }

    #[tokio::test]
    async fn undeclared_host_futures_are_refused() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, ..) = overlapping(&component).await?;
        agent.store.spawn(async |_| std::future::pending().await)?;
        assert!(agent.refusal().contains("queued work"));
        agent.settle().await?;
        assert!(agent.refusal().contains("6 pending host future(s)"));
        agent
            .instance
            .capture_suspended(&mut agent.store, 1, |_| ())?;
        Ok(())
    }

    /// The embedder finds its record of each call by the activity.
    #[tokio::test]
    async fn a_capture_names_the_activity_of_each_call() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = Agent::new(&component).await?;
        let imports = Arc::new(Mutex::new(Vec::new()));
        let seen = imports.clone();
        agent
            .store
            .as_context_mut()
            .set_runtime_observer(Arc::new(move |event| {
                if let RuntimeObservation::ActivityStarted {
                    activity,
                    kind: RuntimeActivityKind::Import,
                } = event
                {
                    seen.lock().unwrap().push(Some(activity));
                }
            }))?;
        agent.start("run", 1, 3)?;
        agent.settle().await?;
        let image = agent.capture()?;
        assert_eq!(image.locals.activities, *imports.lock().unwrap());
        assert_eq!(image.locals.activities.len(), 3);
        Ok(())
    }

    /// Restores `image` with calls that never complete.
    fn restore_tasks(agent: &mut Agent, image: &SuspendedImage) -> Result<()> {
        let calls = image
            .calls
            .iter()
            .map(|call| call.reissue(&mut agent.store, std::future::pending::<Result<(u32,)>>()))
            .collect();
        let contexts = vec![None; image.tasks.len()];
        agent
            .instance
            .restore_suspended(&mut agent.store, image, contexts, calls, vec![])
    }

    #[tokio::test]
    async fn malformed_images_are_refused_before_anything_changes() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("reader", 0, 0)?;
        agent.start("run", 1, 2)?;
        agent.settle().await?;
        let image = agent.capture()?;
        let good = &image.tasks;
        assert_eq!(good.tasks.len(), 2);
        assert_eq!(good.sets.len(), 3);
        assert_eq!(good.calls.len(), 2);
        assert_eq!(good.streams[0].pending_read.unwrap().task, 0);
        let handle = good.calls[0].handle;
        let used = good.calls[1].handle;

        let mut bad: Vec<(&str, SuspendedImage)> = Vec::new();
        let mut add = |what, change: &dyn Fn(&mut SuspendedImage)| {
            let mut image = good.clone();
            change(&mut image);
            assert_ne!(&image, good, "{what}");
            bad.push((what, image));
        };
        for wrong in [1, 1000, u32::MAX] {
            add("instance of a set", &|i| i.sets[0].instance = wrong);
            add("instance of a task", &|i| i.tasks[0].instance = wrong);
            add("instance of a stream", &|i| i.streams[0].instance = wrong);
        }
        for wrong in [0, 1000, u32::MAX] {
            add("handle of a set", &|i| i.sets[2].handle = wrong);
            add("handle of a call", &|i| i.calls[0].handle = wrong);
            add("writable handle", &|i| i.streams[0].write.handle = wrong);
            add("readable handle", &|i| i.streams[0].read.handle = wrong);
            add("set of a task", &|i| i.tasks[0].set = wrong);
            add("set of a call", &|i| i.calls[0].set = Some(wrong));
            add("set of a stream", &|i| i.streams[0].read.set = Some(wrong));
        }
        for wrong in [2, u32::MAX] {
            add("task of a call", &|i| i.calls[0].task = wrong);
            add("task of a read", &|i| read(i).task = wrong);
        }
        for wrong in [1000, u32::MAX] {
            add("export", &|i| i.tasks[0].export = wrong);
            add("type of a call", &|i| i.calls[0].ty = wrong);
            add("options of a call", &|i| i.calls[0].options = wrong);
            add("type of a stream", &|i| {
                i.streams[0].ty = TransmitType::Stream(wrong)
            });
            add("options of a read", &|i| read(i).options = wrong);
        }
        for wrong in [65534, 65536, u32::MAX - 3, u32::MAX] {
            add("address of a result", &|i| i.calls[0].retptr = wrong);
        }
        for wrong in [65536, u32::MAX] {
            add("address of a read", &|i| read(i).address = wrong);
            add("length of a read", &|i| read(i).count = wrong);
        }
        for wrong in [0, good.tasks[1].thread, 100_001, u32::MAX] {
            add("thread", &|i| i.tasks[0].thread = wrong);
        }
        add("two calls with one handle", &|i| i.calls[1].handle = handle);
        add("a set with the handle of a call", &|i| {
            i.sets[2].handle = used
        });
        add("a set twice", &|i| i.sets.push(i.sets[0]));
        add("a set too many", &|i| {
            i.sets.push(WaitableSetImage {
                instance: 0,
                handle: 200,
            })
        });
        add("one set for two tasks", &|i| {
            i.tasks[0].set = i.tasks[1].set
        });
        add("no set", &|i| i.sets.clear());
        add("no task", &|i| i.tasks.clear());

        for (what, image_tasks) in bad {
            let mut agent = Agent::without_tasks(&component, &image).await?;
            assert!(restore_tasks(&mut agent, &image_tasks).is_err(), "{what}");
            // Nothing has changed: the handles are the same, and the good
            // image still restores.
            assert!(agent.is_idle(), "{what}");
            let handles = agent.instance.capture_handle_tables(&mut agent.store)?;
            assert_eq!(handles, image.handles, "{what}");
            restore_tasks(&mut agent, good)?;
        }
        Ok(())
    }

    fn read(image: &mut SuspendedImage) -> &mut StreamReadImage {
        image.streams[0].pending_read.as_mut().unwrap()
    }

    #[tokio::test]
    async fn wrong_reissued_calls_are_refused_before_anything_changes() -> Result<()> {
        let component = Component::new(&engine()?, GUEST)?;
        let (mut agent, ..) = overlapping(&component).await?;
        let image = agent.capture()?;
        let mut other = Agent::new(&component).await?;
        let good = |call: &CallImage, store: &mut Store<()>| {
            call.reissue(store.as_context_mut(), ready(Ok((1u32,))))
        };
        for what in ["none", "order", "result type", "store"] {
            let mut agent = Agent::without_tasks(&component, &image).await?;
            let store = &mut agent.store;
            let mut calls: Vec<_> = image.tasks.calls.iter().map(|c| good(c, store)).collect();
            let last = image.tasks.calls.last().unwrap();
            match what {
                "none" => calls.clear(),
                "order" => calls.swap(0, 1),
                "result type" => {
                    calls.pop();
                    calls.push(last.reissue(&mut *store, ready(Ok((1u64,)))));
                }
                "store" => {
                    calls.pop();
                    calls.push(good(last, &mut other.store));
                }
                _ => bail!("unknown case"),
            }
            let result = agent.restore_tasks(&image, calls);
            assert!(result.is_err(), "{what}");
            assert!(agent.is_idle(), "{what}");
            restore_tasks(&mut agent, &image.tasks)?;
        }
        // A target that is not idle is refused too.
        assert!(restore_tasks(&mut agent, &image.tasks).is_err());
        Ok(())
    }

    /// What the host did with its parts of futures and streams.
    #[derive(Default)]
    struct EndsState {
        sources: HashMap<u32, mpsc::UnboundedSender<Vec<u8>>>,
        values: HashMap<u32, oneshot::Sender<u32>>,
        gates: HashMap<u32, oneshot::Sender<()>>,
        /// What the guest wrote, by the number of the consumer.
        written: Vec<(u32, u32)>,
        /// Each other thing that happened, in order.
        log: Vec<String>,
        /// Readers that the host has not piped.
        kept: Vec<FutureReader<u32>>,
        /// The identifier of each reader that came from the guest, by the
        /// number of its consumer.
        came: Vec<(u32, Option<u64>)>,
        /// The copy of stream 40, which the guest gets a second time.
        twin: Option<StreamAny>,
    }

    /// The host's parts of futures and streams. The guest numbers them, and the
    /// host uses these numbers as the identifiers. It gives none to those from
    /// 100. From 50 it intercepts the writes of the guest.
    #[derive(Clone, Default)]
    struct Ends(Arc<Mutex<EndsState>>);

    /// Gives each message of its channel as one buffer. Number 9 does not let a
    /// read be cancelled.
    struct Source {
        id: u32,
        rx: mpsc::UnboundedReceiver<Vec<u8>>,
        ends: Ends,
        polled: bool,
    }

    impl StreamProducer<()> for Source {
        type Item = u8;
        type Buffer = VecBuffer<u8>;

        fn poll_produce<'a>(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            _: StoreContextMut<'a, ()>,
            mut destination: Destination<'a, u8, VecBuffer<u8>>,
            finish: bool,
        ) -> Poll<Result<StreamResult>> {
            if !std::mem::replace(&mut self.polled, true) {
                self.ends.log(format!("poll {}", self.id));
            }
            Poll::Ready(Ok(match self.rx.poll_recv(cx) {
                Poll::Ready(Some(items)) => {
                    destination.set_buffer(items.into());
                    StreamResult::Completed
                }
                Poll::Ready(None) => StreamResult::Dropped,
                Poll::Pending if finish && self.id != 9 => StreamResult::Cancelled,
                Poll::Pending => return Poll::Pending,
            }))
        }
    }

    /// Takes what the guest writes once its gate is open. Number 8 takes the
    /// first item before that. Number 7 does not let a write be cancelled, and
    /// number 60 takes nothing and is gone once its gate is open.
    struct Sink {
        id: u32,
        gate: Option<oneshot::Receiver<()>>,
        ends: Ends,
    }

    impl Sink {
        fn poll<T: wasmtime::component::Lift + Copy + 'static>(
            &mut self,
            cx: &mut Context<'_>,
            mut store: StoreContextMut<'_, ()>,
            mut source: SourceOf<'_, T>,
            finish: bool,
            number: fn(T) -> u32,
        ) -> Poll<Result<StreamResult>> {
            let mut items = Vec::with_capacity(16);
            if let Some(gate) = &mut self.gate {
                if Pin::new(gate).poll(cx).is_pending() {
                    if finish && self.id != 7 {
                        return Poll::Ready(Ok(StreamResult::Cancelled));
                    }
                    if self.id == 8 {
                        source.read_count(store.as_context_mut(), &mut items, 1)?;
                    }
                    return Poll::Pending;
                }
                self.gate = None;
            }
            if self.id == 60 {
                return Poll::Ready(Ok(StreamResult::Dropped));
            }
            source.read(store, &mut items)?;
            let mut ends = self.ends.0.lock().unwrap();
            ends.written
                .extend(items.into_iter().map(|item| (self.id, number(item))));
            Poll::Ready(Ok(StreamResult::Completed))
        }
    }

    impl StreamConsumer<()> for Sink {
        type Item = u8;

        fn poll_consume(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            store: StoreContextMut<'_, ()>,
            source: SourceOf<'_, u8>,
            finish: bool,
        ) -> Poll<Result<StreamResult>> {
            self.poll(cx, store, source, finish, u32::from)
        }
    }

    impl FutureConsumer<()> for Sink {
        type Item = u32;

        fn poll_consume(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            store: StoreContextMut<'_, ()>,
            source: SourceOf<'_, u32>,
            finish: bool,
        ) -> Poll<Result<()>> {
            self.poll(cx, store, source, finish, |item| item)
                .map(|result| result.map(drop))
        }
    }

    /// Logs the start of each write and lets the consumer take it.
    struct LogWrites(u32, Ends);

    impl<T: 'static> GuestWriteInterceptor<(), T> for LogWrites {
        fn write_started(self: Pin<&mut Self>, _: StoreContextMut<'_, ()>) -> Result<()> {
            self.1.log(format!("write {}", self.0));
            Ok(())
        }

        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            store: StoreContextMut<'_, ()>,
            source: SourceOf<'_, T>,
            finish: bool,
            native: &mut dyn FnMut(
                &mut Context<'_>,
                StoreContextMut<'_, ()>,
                SourceOf<'_, T>,
                bool,
            ) -> Poll<Result<StreamResult>>,
        ) -> Poll<Result<StreamResult>> {
            native(cx, store, source, finish)
        }
    }

    /// Runs a closure at the start of each write and lets the consumer take it.
    struct OnWrite<F>(F);

    impl<F> GuestWriteInterceptor<(), u8> for OnWrite<F>
    where
        F: FnMut(StoreContextMut<'_, ()>) -> Result<()> + Send + Unpin + 'static,
    {
        fn write_started(mut self: Pin<&mut Self>, store: StoreContextMut<'_, ()>) -> Result<()> {
            (self.0)(store)
        }

        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            store: StoreContextMut<'_, ()>,
            source: SourceOf<'_, u8>,
            finish: bool,
            native: &mut dyn FnMut(
                &mut Context<'_>,
                StoreContextMut<'_, ()>,
                SourceOf<'_, u8>,
                bool,
            ) -> Poll<Result<StreamResult>>,
        ) -> Poll<Result<StreamResult>> {
            native(cx, store, source, finish)
        }
    }

    /// Takes what the guest writes itself when the consumer is gone, so that the
    /// guest does not hear of that.
    struct Absorb(u32, Ends);

    impl GuestWriteInterceptor<(), u8> for Absorb {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            mut store: StoreContextMut<'_, ()>,
            mut source: SourceOf<'_, u8>,
            finish: bool,
            native: &mut dyn FnMut(
                &mut Context<'_>,
                StoreContextMut<'_, ()>,
                SourceOf<'_, u8>,
                bool,
            ) -> Poll<Result<StreamResult>>,
        ) -> Poll<Result<StreamResult>> {
            let result = native(cx, store.as_context_mut(), source.reborrow(), finish);
            if !matches!(result, Poll::Ready(Ok(StreamResult::Dropped))) {
                return result;
            }
            let mut items = Vec::with_capacity(16);
            source.read(store, &mut items)?;
            let mut ends = self.1.0.lock().unwrap();
            ends.written
                .extend(items.into_iter().map(|item| (self.0, item.into())));
            Poll::Ready(Ok(StreamResult::Completed))
        }
    }

    fn identifier(id: u32) -> Option<u64> {
        (id < 100).then_some(id.into())
    }

    impl Ends {
        fn log(&self, what: String) {
            self.0.lock().unwrap().log.push(what);
        }

        fn take_log(&self) -> Vec<String> {
            std::mem::take(&mut self.0.lock().unwrap().log)
        }

        fn written(&self) -> Vec<(u32, u32)> {
            self.0.lock().unwrap().written.clone()
        }

        fn send(&self, id: u32, items: &[u8]) {
            let ends = self.0.lock().unwrap();
            ends.sources[&id].send(items.to_vec()).unwrap();
        }

        /// Ends stream `id`.
        fn end(&self, id: u32) {
            self.0.lock().unwrap().sources.remove(&id).unwrap();
        }

        fn resolve(&self, id: u32, value: u32) {
            let tx = self.0.lock().unwrap().values.remove(&id).unwrap();
            tx.send(value).unwrap();
        }

        fn open(&self, id: u32) {
            let tx = self.0.lock().unwrap().gates.remove(&id).unwrap();
            tx.send(()).unwrap();
        }

        fn producer(&self, id: u32) -> Source {
            let (tx, rx) = mpsc::unbounded_channel();
            self.0.lock().unwrap().sources.insert(id, tx);
            Source {
                id,
                rx,
                ends: self.clone(),
                polled: false,
            }
        }

        fn source(&self, mut store: StoreContextMut<'_, ()>, id: u32) -> Result<StreamReader<u8>> {
            let mut reader = StreamReader::new(&mut store, self.producer(id))?;
            if let Some(id) = identifier(id) {
                reader.set_host_end_id(&mut store, id)?;
            }
            Ok(reader)
        }

        fn future_producer(&self, id: u32) -> impl Future<Output = Result<u32>> + Send + use<> {
            let (tx, rx) = oneshot::channel();
            self.0.lock().unwrap().values.insert(id, tx);
            async move { Ok(rx.await?) }
        }

        fn configure_value(
            &self,
            mut store: StoreContextMut<'_, ()>,
            id: u32,
            reader: &mut FutureReader<u32>,
        ) -> Result<()> {
            if let Some(id) = identifier(id) {
                reader.set_host_end_id(&mut store, id)?;
            }
            let ends = self.clone();
            reader.register_terminal_observer(&mut store, move |consumption| {
                ends.log(format!("{consumption:?} {id}"));
            })
        }

        fn value(&self, mut store: StoreContextMut<'_, ()>, id: u32) -> Result<FutureReader<u32>> {
            let mut reader = FutureReader::new(&mut store, self.future_producer(id))?;
            self.configure_value(store, id, &mut reader)?;
            Ok(reader)
        }

        fn gate(&self, id: u32) -> Sink {
            let (tx, rx) = oneshot::channel();
            self.0.lock().unwrap().gates.insert(id, tx);
            Sink {
                id,
                gate: Some(rx),
                ends: self.clone(),
            }
        }

        fn sink(
            &self,
            mut store: StoreContextMut<'_, ()>,
            id: u32,
            mut reader: StreamReader<u8>,
        ) -> Result<()> {
            let came = reader.host_end_id(&mut store)?;
            self.0.lock().unwrap().came.push((id, came));
            if let Some(id) = identifier(id) {
                reader.set_host_end_id(&mut store, id)?;
            }
            if id == 60 {
                reader.intercept_guest_writes(&mut store, Absorb(id, self.clone()))?;
            } else if id >= 50 {
                reader.intercept_guest_writes(&mut store, LogWrites(id, self.clone()))?;
            }
            reader.pipe(store, self.gate(id))
        }

        /// Numbers 30 to 39 keep the reader.
        fn settle(
            &self,
            mut store: StoreContextMut<'_, ()>,
            id: u32,
            mut reader: FutureReader<u32>,
        ) -> Result<()> {
            let came = reader.host_end_id(&mut store)?;
            self.0.lock().unwrap().came.push((id, came));
            if let Some(id) = identifier(id) {
                reader.set_host_end_id(&mut store, id)?;
            }
            if id >= 50 {
                reader.intercept_guest_writes(&mut store, LogWrites(id, self.clone()))?;
            }
            if (30..40).contains(&id) {
                self.0.lock().unwrap().kept.push(reader);
                return Ok(());
            }
            reader.pipe(store, self.gate(id))
        }

        /// Pipes the reader that the host kept.
        fn pipe_kept(&self, store: &mut Store<()>, id: u32) -> Result<()> {
            let reader = self.0.lock().unwrap().kept.pop().unwrap();
            reader.pipe(store, self.gate(id))
        }

        fn link(&self, root: &mut LinkerInstance<'_, ()>) -> Result<()> {
            let ends = self.clone();
            root.func_wrap("source", move |mut store, (id,): (u32,)| {
                let twin = ends.0.lock().unwrap().twin.take();
                if let Some(twin) = twin {
                    return Ok((StreamReader::<u8>::try_from_stream_any(twin)?,));
                }
                let mut reader = ends.source(store.as_context_mut(), id)?;
                if id == 40 {
                    let any = reader.try_into_stream_any(&mut store)?;
                    ends.0.lock().unwrap().twin = Some(any.clone());
                    reader = StreamReader::try_from_stream_any(any)?;
                }
                Ok((reader,))
            })?;
            let ends = self.clone();
            root.func_wrap("value", move |store, (id,): (u32,)| {
                Ok((ends.value(store, id)?,))
            })?;
            let ends = self.clone();
            root.func_wrap("sink", move |store, (id, s): (u32, StreamReader<u8>)| {
                ends.sink(store, id, s)
            })?;
            let ends = self.clone();
            root.func_wrap("settle", move |store, (id, f): (u32, FutureReader<u32>)| {
                ends.settle(store, id, f)
            })?;
            let ends = self.clone();
            root.func_wrap("pair", move |mut store, (id,): (u32,)| {
                let reader = ends.value(store.as_context_mut(), id)?;
                ends.settle(store, id, reader)
            })?;
            Ok(())
        }

        /// Makes the host's part of each end of `image` that is not done, as
        /// the imports of the guest did.
        fn restore(&self, store: &mut Store<()>, image: &Image) -> Vec<HostEnd> {
            assert_eq!(image.tasks.host_ends.len(), image.locals.host_ends.len());
            let mut out = Vec::new();
            for (end, id) in image.tasks.host_ends.iter().zip(&image.locals.host_ends) {
                if end.state.is_done() {
                    continue;
                }
                let id = u32::try_from(id.unwrap()).unwrap();
                let ends = self.clone();
                out.push(match (end.ty, end.state) {
                    (TransmitType::Stream(_), HostEndState::Readable { .. }) => {
                        end.produce_stream(&mut *store, ends.producer(id), move |store, r| {
                            r.set_host_end_id(store, id.into())
                        })
                    }
                    (TransmitType::Future(_), HostEndState::Readable { .. }) => {
                        let producer = ends.future_producer(id);
                        end.produce_future(&mut *store, producer, move |store, r| {
                            ends.configure_value(store, id, r)
                        })
                    }
                    (TransmitType::Stream(_), _) => {
                        end.consume_stream(&mut *store, move |store, r| ends.sink(store, id, r))
                    }
                    (TransmitType::Future(_), _) => {
                        end.consume_future(&mut *store, move |store, r| ends.settle(store, id, r))
                    }
                });
            }
            out
        }
    }

    /// Every export takes a number `id` of a stream or future of the host.
    ///
    /// * `read(id, n + 16 * h)` reads a stream with a buffer of `n` bytes and
    ///   returns them as decimal digits. With `h` it waits for host call `h`
    ///   after the stream has ended, and only then drops its end.
    /// * `late(id, n)` waits for host call `10 * id` before it does the same.
    /// * `two(id, _)` reads one byte of the streams `id` and `id + 1` each, and
    ///   returns them as two digits.
    /// * `await(id, h)` returns the value of a future. With `h` it waits for
    ///   host call `h` after the read, and only then drops its end.
    /// * `write(id, n + 16 * h)` writes the bytes 1 to `n` and returns the code
    ///   of the event. With `h` it then waits for host call `h`, writes the bytes
    ///   again, which must not block, and returns the code of that.
    ///   `leave-write` returns at once and leaves the write pending.
    ///   `cancel-write` cancels the write, which must not settle at once.
    /// * `twins(id, _)` opens a stream twice, and waits for host call `10 * id`.
    /// * `give(id, m)` gives the host a future. It waits for host call `10 * id`
    ///   and then writes 7 (`m` = 0), writes 7 and waits for that (`m` = 1), or
    ///   writes 7 at once and then waits for host call `10 * id` with its end
    ///   (`m` = 2). It returns 50 for an immediate write, else 100 plus the code.
    /// * `cancel(id, _)` cancels a read, and waits for host call `10 * id`.
    /// * `leave-read(id, _)` leaves a read pending and returns at once.
    /// * `pair(id, _)` makes the host pipe a future of its own, and waits for
    ///   host call `10 * id`.
    /// * `back(id, _)` gives the future `id` of the host to the consumer
    ///   `id + 1`, the stream `id + 2` to `id + 3`, and to `id + 4` a stream of
    ///   its own whose writable end it has dropped.
    /// * `get` reads a future of the guest, which `put(id, _)` writes with the
    ///   result of host call `id`.
    const ENDS: &str = r#"
(component
  (type $bytes (stream u8))
  (type $value (future u32))
  (import "call" (func $call async (param "id" u32) (result u32)))
  (import "source" (func $source (param "id" u32) (result $bytes)))
  (import "value" (func $value-of (param "id" u32) (result $value)))
  (import "sink" (func $sink (param "id" u32) (param "s" $bytes)))
  (import "settle" (func $settle (param "id" u32) (param "f" $value)))
  (import "pair" (func $pair (param "id" u32)))
  (core module $memory (memory (export "mem") 1))
  (core instance $memory (instantiate $memory))
  (core func $call (canon lower (func $call) async (memory (core memory $memory "mem"))))
  (core func $source (canon lower (func $source)))
  (core func $value-of (canon lower (func $value-of)))
  (core func $sink (canon lower (func $sink)))
  (core func $settle (canon lower (func $settle)))
  (core func $pair (canon lower (func $pair)))
  (core func $return (canon task.return (result u32)))
  (core func $set.new (canon waitable-set.new))
  (core func $set.drop (canon waitable-set.drop))
  (core func $join (canon waitable.join))
  (core func $subtask.drop (canon subtask.drop))
  (core func $context.get (canon context.get i32 0))
  (core func $context.set (canon context.set i32 0))
  (core func $s.new (canon stream.new $bytes))
  (core func $s.read (canon stream.read $bytes async (memory (core memory $memory "mem"))))
  (core func $s.write (canon stream.write $bytes async (memory (core memory $memory "mem"))))
  (core func $s.cancel (canon stream.cancel-read $bytes async))
  (core func $s.cancel-w (canon stream.cancel-write $bytes async))
  (core func $s.drop-r (canon stream.drop-readable $bytes))
  (core func $s.drop-w (canon stream.drop-writable $bytes))
  (core func $f.new (canon future.new $value))
  (core func $f.read (canon future.read $value async (memory (core memory $memory "mem"))))
  (core func $f.write (canon future.write $value async (memory (core memory $memory "mem"))))
  (core func $f.drop-r (canon future.drop-readable $value))
  (core func $f.drop-w (canon future.drop-writable $value))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "call" (func $call (param i32 i32) (result i32)))
    (import "" "source" (func $source (param i32) (result i32)))
    (import "" "value" (func $value (param i32) (result i32)))
    (import "" "sink" (func $sink (param i32 i32)))
    (import "" "settle" (func $settle (param i32 i32)))
    (import "" "pair" (func $pair (param i32)))
    (import "" "return" (func $return (param i32)))
    (import "" "set.new" (func $set.new (result i32)))
    (import "" "set.drop" (func $set.drop (param i32)))
    (import "" "join" (func $join (param i32 i32)))
    (import "" "subtask.drop" (func $subtask.drop (param i32)))
    (import "" "context.get" (func $context.get (result i32)))
    (import "" "context.set" (func $context.set (param i32)))
    (import "" "s.new" (func $s.new (result i64)))
    (import "" "s.read" (func $s.read (param i32 i32 i32) (result i32)))
    (import "" "s.write" (func $s.write (param i32 i32 i32) (result i32)))
    (import "" "s.cancel" (func $s.cancel (param i32) (result i32)))
    (import "" "s.cancel-w" (func $s.cancel-w (param i32) (result i32)))
    (import "" "s.drop-r" (func $s.drop-r (param i32)))
    (import "" "s.drop-w" (func $s.drop-w (param i32)))
    (import "" "f.new" (func $f.new (result i64)))
    (import "" "f.read" (func $f.read (param i32 i32) (result i32)))
    (import "" "f.write" (func $f.write (param i32 i32) (result i32)))
    (import "" "f.drop-r" (func $f.drop-r (param i32)))
    (import "" "f.drop-w" (func $f.drop-w (param i32)))

    ;; A task block has the set, the end, the result so far, the second
    ;; parameter, at 20 the host call to wait for, at 24 whether `late` has begun
    ;; to read, and at 32 the buffer.
    ;; Address 256 is the writable end for `put`.
    (global $next (mut i32) (i32.const 1024))
    (func $task (param $n i32) (result i32)
      (local $b i32)
      (local.set $b (global.get $next))
      (global.set $next (i32.add (global.get $next) (i32.const 128)))
      (call $context.set (local.get $b))
      (i32.store (local.get $b) (call $set.new))
      (i32.store offset=12 (local.get $b) (local.get $n))
      (local.get $b))
    (func $wait (param $b i32) (result i32)
      (i32.or (i32.shl (i32.load (local.get $b)) (i32.const 4)) (i32.const 2)))
    ;; Fails unless an operation has blocked, and waits for its end.
    (func $blocked (param $b i32) (param $end i32) (param $code i32)
      (if (i32.ne (local.get $code) (i32.const -1)) (then unreachable))
      (call $join (local.get $end) (i32.load (local.get $b))))
    (func $wait-call (param $b i32) (param $id i32) (result i32)
      (local $status i32)
      (local.set $status
        (call $call (local.get $id) (i32.add (local.get $b) (i32.const 64))))
      (if (i32.ne (i32.and (local.get $status) (i32.const 15)) (i32.const 1))
        (then unreachable))
      (call $join (i32.shr_u (local.get $status) (i32.const 4)) (i32.load (local.get $b)))
      (call $wait (local.get $b)))
    (func $exit (param $result i32) (result i32)
      (call $return (local.get $result))
      (i32.const 0))
    ;; Like $exit for a task that has dropped everything it waited for.
    (func $finish (param $result i32) (result i32)
      (call $set.drop (i32.load (call $context.get)))
      (call $exit (local.get $result)))
    ;; Returns whether an event is the end of a host call, and drops that.
    (func $called (param $event i32) (param $h i32) (result i32)
      (if (i32.ne (local.get $event) (i32.const 1)) (then (return (i32.const 0))))
      (call $subtask.drop (local.get $h))
      (i32.const 1))

    ;; Adds the bytes of a read to the result. Returns whether the stream ended.
    (func $got (param $b i32) (param $code i32) (result i32)
      (local $i i32)
      (block $done
        (loop $again
          (br_if $done
            (i32.ge_u (local.get $i) (i32.shr_u (local.get $code) (i32.const 4))))
          (i32.store offset=8 (local.get $b)
            (i32.add
              (i32.mul (i32.load offset=8 (local.get $b)) (i32.const 10))
              (i32.load8_u offset=32 (i32.add (local.get $b) (local.get $i)))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $again)))
      (i32.and (local.get $code) (i32.const 1)))
    (func $read-end (param $b i32) (result i32)
      (if (i32.load offset=20 (local.get $b))
        (then (return
          (call $wait-call (local.get $b) (i32.load offset=20 (local.get $b))))))
      (call $s.drop-r (i32.load offset=4 (local.get $b)))
      (call $finish (i32.load offset=8 (local.get $b))))
    ;; Reads until a read blocks or the stream ends.
    (func $pump (param $b i32) (result i32)
      (local $code i32)
      (loop $again
        (local.set $code
          (call $s.read
            (i32.load offset=4 (local.get $b))
            (i32.add (local.get $b) (i32.const 32))
            (i32.load offset=12 (local.get $b))))
        (if (i32.eq (local.get $code) (i32.const -1))
          (then (return (call $wait (local.get $b)))))
        (br_if $again (i32.eqz (call $got (local.get $b) (local.get $code)))))
      (call $read-end (local.get $b)))
    (func $open (param $id i32) (param $n i32) (result i32)
      (local $b i32)
      (local.set $b (call $task (i32.and (local.get $n) (i32.const 15))))
      (i32.store offset=20 (local.get $b) (i32.shr_u (local.get $n) (i32.const 4)))
      (i32.store offset=4 (local.get $b) (call $source (local.get $id)))
      (call $join (i32.load offset=4 (local.get $b)) (i32.load (local.get $b)))
      (local.get $b))
    (func (export "read") (param $id i32) (param $n i32) (result i32)
      (call $pump (call $open (local.get $id) (local.get $n))))
    (func $read-cb (export "read-cb") (param $event i32) (param $h i32) (param $code i32)
      (result i32)
      (local $b i32)
      (local.set $b (call $context.get))
      (if (call $called (local.get $event) (local.get $h))
        (then
          (i32.store offset=20 (local.get $b) (i32.const 0))
          (return (call $read-end (local.get $b)))))
      (if (i32.ne (local.get $event) (i32.const 2)) (then unreachable))
      (if (call $got (local.get $b) (local.get $code))
        (then (return (call $read-end (local.get $b)))))
      (call $pump (local.get $b)))
    (func (export "late") (param $id i32) (param $n i32) (result i32)
      (call $wait-call
        (call $open (local.get $id) (local.get $n))
        (i32.mul (local.get $id) (i32.const 10))))
    (func (export "late-cb") (param $event i32) (param $h i32) (param i32) (result i32)
      ;; The second host call is the one after the end of the stream.
      (if (i32.and
            (i32.eq (local.get $event) (i32.const 1))
            (i32.eqz (i32.load offset=24 (call $context.get))))
        (then
          (call $subtask.drop (local.get $h))
          (i32.store offset=24 (call $context.get) (i32.const 1))
          (return (call $pump (call $context.get)))))
      (call $read-cb (local.get 0) (local.get 1) (local.get 2)))

    (func (export "two") (param $id i32) (param i32) (result i32)
      (local $b i32) (local $i i32) (local $end i32)
      (local.set $b (call $task (i32.const 2)))
      (loop $again
        (local.set $end (call $source (i32.add (local.get $id) (local.get $i))))
        (call $blocked (local.get $b) (local.get $end)
          (call $s.read
            (local.get $end)
            (i32.add (i32.add (local.get $b) (i32.const 32)) (local.get $i))
            (i32.const 1)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $again (i32.lt_u (local.get $i) (i32.const 2))))
      (call $wait (local.get $b)))
    (func (export "two-cb") (param i32) (param $end i32) (param i32) (result i32)
      (local $b i32)
      (local.set $b (call $context.get))
      (call $s.drop-r (local.get $end))
      (i32.store offset=12 (local.get $b)
        (i32.sub (i32.load offset=12 (local.get $b)) (i32.const 1)))
      (if (i32.load offset=12 (local.get $b))
        (then (return (call $wait (local.get $b)))))
      (call $finish
        (i32.add
          (i32.mul (i32.load8_u offset=32 (local.get $b)) (i32.const 10))
          (i32.load8_u offset=33 (local.get $b)))))

    (func (export "await") (param $id i32) (param $hold i32) (result i32)
      (local $b i32)
      (local.set $b (call $task (local.get $hold)))
      (i32.store offset=4 (local.get $b) (call $value (local.get $id)))
      (call $blocked (local.get $b) (i32.load offset=4 (local.get $b))
        (call $f.read
          (i32.load offset=4 (local.get $b))
          (i32.add (local.get $b) (i32.const 32))))
      (call $wait (local.get $b)))
    (func (export "await-cb") (param $event i32) (param $h i32) (param i32) (result i32)
      (local $b i32)
      (local.set $b (call $context.get))
      (drop (call $called (local.get $event) (local.get $h)))
      (if (i32.and
            (i32.eq (local.get $event) (i32.const 4))
            (i32.ne (i32.load offset=12 (local.get $b)) (i32.const 0)))
        (then (return
          (call $wait-call (local.get $b) (i32.load offset=12 (local.get $b))))))
      (call $f.drop-r (i32.load offset=4 (local.get $b)))
      (call $finish (i32.load offset=32 (local.get $b))))

    (func $write-again (param $b i32) (result i32)
      (call $s.write
        (i32.load offset=4 (local.get $b))
        (i32.add (local.get $b) (i32.const 32))
        (i32.load offset=12 (local.get $b))))
    (func $write (export "write") (param $id i32) (param $n i32) (result i32)
      (local $b i32) (local $ends i64)
      (local.set $b (call $task (i32.and (local.get $n) (i32.const 15))))
      (i32.store offset=20 (local.get $b) (i32.shr_u (local.get $n) (i32.const 4)))
      (local.set $ends (call $s.new))
      (i32.store offset=4 (local.get $b)
        (i32.wrap_i64 (i64.shr_u (local.get $ends) (i64.const 32))))
      (call $sink (local.get $id) (i32.wrap_i64 (local.get $ends)))
      (i64.store offset=32 (local.get $b) (i64.const 0x0807060504030201))
      (call $blocked (local.get $b) (i32.load offset=4 (local.get $b))
        (call $write-again (local.get $b)))
      (call $wait (local.get $b)))
    (func (export "write-cb") (param $event i32) (param $h i32) (param $code i32) (result i32)
      (local $b i32)
      (local.set $b (call $context.get))
      (if (call $called (local.get $event) (local.get $h))
        (then
          (i32.store offset=20 (local.get $b) (i32.const 0))
          (local.set $code (call $write-again (local.get $b)))
          (if (i32.eq (local.get $code) (i32.const -1)) (then unreachable)))
        (else (if (i32.ne (local.get $event) (i32.const 3)) (then unreachable))))
      (if (i32.load offset=20 (local.get $b))
        (then (return
          (call $wait-call (local.get $b) (i32.load offset=20 (local.get $b))))))
      (call $s.drop-w (i32.load offset=4 (local.get $b)))
      (call $finish (local.get $code)))
    (func (export "cancel-write") (param $id i32) (param $n i32) (result i32)
      (local $wait i32)
      (local.set $wait (call $write (local.get $id) (local.get $n)))
      (if (i32.ne
            (call $s.cancel-w (i32.load offset=4 (call $context.get)))
            (i32.const -1))
        (then unreachable))
      (local.get $wait))
    (func (export "twins") (param $id i32) (param i32) (result i32)
      (drop (call $source (local.get $id)))
      (drop (call $source (local.get $id)))
      (call $wait-call (call $task (i32.const 0)) (i32.mul (local.get $id) (i32.const 10))))
    (func (export "leave-write") (param $id i32) (param $n i32) (result i32)
      (drop (call $write (local.get $id) (local.get $n)))
      (call $exit (i32.const 1)))

    (func $give-write (param $b i32) (result i32)
      (call $f.write
        (i32.load offset=4 (local.get $b))
        (i32.add (local.get $b) (i32.const 32))))
    (func (export "give") (param $id i32) (param $mode i32) (result i32)
      (local $b i32) (local $ends i64)
      (local.set $b (call $task (local.get $mode)))
      (local.set $ends (call $f.new))
      (i32.store offset=4 (local.get $b)
        (i32.wrap_i64 (i64.shr_u (local.get $ends) (i64.const 32))))
      (call $settle (local.get $id) (i32.wrap_i64 (local.get $ends)))
      (i32.store offset=32 (local.get $b) (i32.const 7))
      (if (i32.eq (local.get $mode) (i32.const 1))
        (then
          (call $blocked (local.get $b) (i32.load offset=4 (local.get $b))
            (call $give-write (local.get $b)))
          (return (call $wait (local.get $b)))))
      (call $wait-call (local.get $b) (i32.mul (local.get $id) (i32.const 10))))
    (func (export "give-cb") (param $event i32) (param $h i32) (param $code i32) (result i32)
      (local $b i32) (local $result i32)
      (local.set $b (call $context.get))
      (drop (call $called (local.get $event) (local.get $h)))
      (local.set $result (i32.add (i32.const 100) (local.get $code)))
      ;; For mode 2 the write comes first, and then another host call.
      (if (i32.and
            (i32.eq (local.get $event) (i32.const 1))
            (i32.ne (i32.load offset=12 (local.get $b)) (i32.const 3)))
        (then
          (if (call $give-write (local.get $b)) (then unreachable))
          (if (i32.eq (i32.load offset=12 (local.get $b)) (i32.const 2))
            (then
              (i32.store offset=12 (local.get $b) (i32.const 3))
              (return (call $wait-call (local.get $b) (i32.const 77)))))))
      (if (i32.eq (local.get $event) (i32.const 1))
        (then (local.set $result (i32.const 50))))
      (call $f.drop-w (i32.load offset=4 (local.get $b)))
      (call $finish (local.get $result)))

    (func $read-one (param $id i32) (result i32)
      (local $b i32)
      (local.set $b (call $open (local.get $id) (i32.const 1)))
      (call $blocked (local.get $b) (i32.load offset=4 (local.get $b))
        (call $s.read
          (i32.load offset=4 (local.get $b))
          (i32.add (local.get $b) (i32.const 32))
          (i32.const 1)))
      (local.get $b))
    (func (export "cancel") (param $id i32) (param i32) (result i32)
      (local $b i32)
      (local.set $b (call $read-one (local.get $id)))
      (call $blocked (local.get $b) (i32.load offset=4 (local.get $b))
        (call $s.cancel (i32.load offset=4 (local.get $b))))
      (call $wait-call (local.get $b) (i32.mul (local.get $id) (i32.const 10))))
    (func (export "leave-read") (param $id i32) (param i32) (result i32)
      (drop (call $read-one (local.get $id)))
      (call $exit (i32.const 1)))
    (func (export "pair") (param $id i32) (param i32) (result i32)
      (call $pair (local.get $id))
      (call $wait-call (call $task (i32.const 0)) (i32.mul (local.get $id) (i32.const 10))))
    (func (export "one-cb") (param i32 i32 i32) (result i32)
      (call $exit (i32.const 1)))

    (func (export "back") (param $id i32) (param i32) (result i32)
      (local $ends i64)
      (call $settle (i32.add (local.get $id) (i32.const 1)) (call $value (local.get $id)))
      (call $sink
        (i32.add (local.get $id) (i32.const 3))
        (call $source (i32.add (local.get $id) (i32.const 2))))
      (local.set $ends (call $s.new))
      (call $s.drop-w (i32.wrap_i64 (i64.shr_u (local.get $ends) (i64.const 32))))
      (call $sink
        (i32.add (local.get $id) (i32.const 4))
        (i32.wrap_i64 (local.get $ends)))
      (call $exit (i32.const 1)))

    (func (export "get") (param i32 i32) (result i32)
      (local $b i32) (local $ends i64)
      (local.set $b (call $task (i32.const 0)))
      (local.set $ends (call $f.new))
      (i32.store (i32.const 256)
        (i32.wrap_i64 (i64.shr_u (local.get $ends) (i64.const 32))))
      (i32.store offset=4 (local.get $b) (i32.wrap_i64 (local.get $ends)))
      (call $blocked (local.get $b) (i32.load offset=4 (local.get $b))
        (call $f.read
          (i32.load offset=4 (local.get $b))
          (i32.add (local.get $b) (i32.const 32))))
      (call $wait (local.get $b)))
    (func (export "put") (param $id i32) (param i32) (result i32)
      (call $wait-call (call $task (i32.const 0)) (local.get $id)))
    (func (export "put-cb") (param $event i32) (param $h i32) (param i32) (result i32)
      (drop (call $called (local.get $event) (local.get $h)))
      (if (call $f.write
            (i32.load (i32.const 256))
            (i32.add (call $context.get) (i32.const 64)))
        (then unreachable))
      (call $f.drop-w (i32.load (i32.const 256)))
      (call $finish (i32.const 1))))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $memory "mem"))
    (export "call" (func $call))
    (export "source" (func $source))
    (export "value" (func $value-of))
    (export "sink" (func $sink))
    (export "settle" (func $settle))
    (export "pair" (func $pair))
    (export "return" (func $return))
    (export "set.new" (func $set.new))
    (export "set.drop" (func $set.drop))
    (export "join" (func $join))
    (export "subtask.drop" (func $subtask.drop))
    (export "context.get" (func $context.get))
    (export "context.set" (func $context.set))
    (export "s.new" (func $s.new))
    (export "s.read" (func $s.read))
    (export "s.write" (func $s.write))
    (export "s.cancel" (func $s.cancel))
    (export "s.cancel-w" (func $s.cancel-w))
    (export "s.drop-r" (func $s.drop-r))
    (export "s.drop-w" (func $s.drop-w))
    (export "f.new" (func $f.new))
    (export "f.read" (func $f.read))
    (export "f.write" (func $f.write))
    (export "f.drop-r" (func $f.drop-r))
    (export "f.drop-w" (func $f.drop-w))))))
  (type $f (func async (param "id" u32) (param "n" u32) (result u32)))
  (func (export "read") (type $f)
    (canon lift (core func $i "read") async (callback (core func $i "read-cb"))))
  (func (export "late") (type $f)
    (canon lift (core func $i "late") async (callback (core func $i "late-cb"))))
  (func (export "two") (type $f)
    (canon lift (core func $i "two") async (callback (core func $i "two-cb"))))
  (func (export "await") (type $f)
    (canon lift (core func $i "await") async (callback (core func $i "await-cb"))))
  (func (export "write") (type $f)
    (canon lift (core func $i "write") async (callback (core func $i "write-cb"))))
  (func (export "cancel-write") (type $f)
    (canon lift (core func $i "cancel-write") async (callback (core func $i "write-cb"))))
  (func (export "twins") (type $f)
    (canon lift (core func $i "twins") async (callback (core func $i "one-cb"))))
  (func (export "leave-write") (type $f)
    (canon lift (core func $i "leave-write") async (callback (core func $i "one-cb"))))
  (func (export "give") (type $f)
    (canon lift (core func $i "give") async (callback (core func $i "give-cb"))))
  (func (export "cancel") (type $f)
    (canon lift (core func $i "cancel") async (callback (core func $i "one-cb"))))
  (func (export "leave-read") (type $f)
    (canon lift (core func $i "leave-read") async (callback (core func $i "one-cb"))))
  (func (export "pair") (type $f)
    (canon lift (core func $i "pair") async (callback (core func $i "one-cb"))))
  (func (export "get") (type $f)
    (canon lift (core func $i "get") async (callback (core func $i "await-cb"))))
  (func (export "put") (type $f)
    (canon lift (core func $i "put") async (callback (core func $i "put-cb"))))
  (func (export "back") (type $f)
    (canon lift (core func $i "back") async (callback (core func $i "one-cb")))))
"#;

    /// Runs one call until it waits.
    async fn waiting(
        component: &Component,
        name: &str,
        id: u32,
        n: u32,
    ) -> Result<(Agent, Running)> {
        let mut agent = Agent::new(component).await?;
        let call = agent.start(name, id, n)?;
        agent.settle().await?;
        Ok((agent, call))
    }

    /// Restores `image` and stages the call that continues its only task.
    async fn continued(
        component: &Component,
        image: &Image,
        ids: &[u32],
        name: &str,
    ) -> Result<(Agent, Running)> {
        let mut agent = Agent::restore(component, image, ids).await?;
        let call = agent.start(name, 0, 0)?;
        Ok((agent, call))
    }

    fn readable(pending: Option<StreamReadImage>) -> HostEndState {
        HostEndState::Readable { pending }
    }

    #[tokio::test]
    async fn a_waiting_read_gets_every_item_of_the_host_once() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        for ready_at_once in [true, false] {
            let (mut agent, call) = waiting(&component, "read", 1, 3).await?;
            agent.host.2.send(1, &[1, 2]);
            agent.settle().await?;
            let image = agent.capture()?;
            assert_eq!(image.locals.host_ends, [Some(1)]);
            assert!(matches!(
                image.tasks.host_ends[0].state,
                HostEndState::Readable {
                    pending: Some(StreamReadImage {
                        task: 0,
                        count: 3,
                        ..
                    })
                }
            ));

            let (mut copy, copy_call) = continued(&component, &image, &[], "read").await?;
            assert_eq!(copy.host.2.take_log(), [""; 0], "nothing runs yet");
            if ready_at_once {
                copy.host.2.send(1, &[3, 4]);
                copy.settle().await?;
            } else {
                copy.settle().await?;
                assert_eq!(copy.host.2.take_log(), ["poll 1"]);
                // The waiting read is the same one, so the image is too.
                let again = copy.capture()?;
                assert_eq!(again.tasks, image.tasks);
                assert_eq!(again.handles, image.handles);
                assert_eq!(again.locals.host_ends, [Some(1)]);
                copy.host.2.send(1, &[3, 4]);
            }
            copy.host.2.send(1, &[5]);
            copy.host.2.end(1);
            assert_eq!(copy.finish(copy_call).await?, 12345);
            assert!(copy.is_idle());

            // The captured store goes on by itself.
            agent.host.2.send(1, &[6]);
            agent.host.2.end(1);
            assert_eq!(agent.finish(call).await?, 126);
            assert!(agent.is_idle());
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_host_recognizes_a_reader_that_comes_back() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let (mut agent, call) = waiting(&component, "back", 1, 0).await?;
        assert_eq!(agent.finish(call).await?, 1);
        let ends = agent.host.2.clone();
        let came = std::mem::take(&mut ends.0.lock().unwrap().came);
        assert_eq!(came, [(2, Some(1)), (4, Some(3)), (5, None)]);

        // The guest makes this future.
        agent.start("give", 11, 0)?;
        agent.settle().await?;
        assert_eq!(ends.0.lock().unwrap().came, [(11, None)]);

        let mut future = ends.value(agent.store.as_context_mut(), 12)?;
        assert_eq!(future.host_end_id(&mut agent.store)?, Some(12));
        future.set_host_end_id(&mut agent.store, 13)?;
        assert_eq!(future.host_end_id(&mut agent.store)?, Some(13));
        future.close(&mut agent.store)?;
        assert!(future.host_end_id(&mut agent.store).is_err());
        let mut stream = ends.source(agent.store.as_context_mut(), 14)?;
        stream.close(&mut agent.store)?;
        assert!(stream.host_end_id(&mut agent.store).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn two_ends_of_one_type_are_not_swapped() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let (mut agent, _) = waiting(&component, "two", 1, 0).await?;
        let image = agent.capture()?;
        assert_eq!(image.locals.host_ends, [Some(1), Some(2)]);
        assert_eq!(image.tasks.host_ends[0].ty, image.tasks.host_ends[1].ty);
        for order in [[1, 2], [2, 1]] {
            let (mut agent, call) = continued(&component, &image, &[], "two").await?;
            for id in order {
                agent.host.2.send(id, &[u8::try_from(id + 3)?]);
                agent.settle().await?;
            }
            assert_eq!(agent.finish(call).await?, 45);
        }
        // The runtime refuses the host's parts in another order.
        let mut agent = Agent::without_tasks(&component, &image).await?;
        let ends = agent.host.2.clone();
        let mut host_ends = ends.restore(&mut agent.store, &image);
        host_ends.reverse();
        let error = agent.restore_with(&image, vec![], host_ends).unwrap_err();
        assert!(error.to_string().contains("in their order"), "{error}");
        assert!(agent.is_idle());
        Ok(())
    }

    #[tokio::test]
    async fn a_stream_that_the_guest_does_not_read_is_carried() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let (mut agent, _) = waiting(&component, "late", 1, 4).await?;
        let image = agent.capture()?;
        assert_eq!(image.tasks.host_ends[0].state, readable(None));
        let (mut agent, call) = continued(&component, &image, &[10], "late").await?;
        agent.host.2.send(1, &[1, 2]);
        agent.host.2.end(1);
        agent.settle().await?;
        assert_eq!(agent.host.2.take_log(), [""; 0], "the guest has not read");
        agent.complete(10, 0).await?;
        assert_eq!(agent.finish(call).await?, 12);
        assert!(agent.is_idle());
        Ok(())
    }

    #[tokio::test]
    async fn a_waiting_read_of_a_future_tells_its_observer_at_delivery() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let (mut agent, _) = waiting(&component, "await", 1, 0).await?;
        let image = agent.capture()?;
        for ready_at_once in [true, false] {
            let (mut agent, call) = continued(&component, &image, &[], "await").await?;
            if !ready_at_once {
                agent.settle().await?;
            }
            agent.host.2.resolve(1, 1234);
            assert_eq!(agent.host.2.take_log(), [""; 0]);
            assert_eq!(agent.finish(call).await?, 1234);
            assert_eq!(agent.host.2.take_log(), ["Delivered 1"]);
            assert!(agent.is_idle());
        }
        Ok(())
    }

    #[tokio::test]
    async fn ends_that_are_done_need_no_part_of_the_host() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;

        // The value of a future was read.
        let (mut agent, _) = waiting(&component, "await", 1, 5).await?;
        agent.host.2.resolve(1, 1234);
        agent.settle().await?;
        let image = agent.capture()?;
        assert_eq!(image.tasks.host_ends[0].state, HostEndState::ReadableDone);
        let (mut agent, call) = continued(&component, &image, &[5], "await").await?;
        agent.settle().await?;
        let again = agent.capture()?;
        assert_eq!(again.tasks, image.tasks);
        agent.complete(5, 0).await?;
        assert_eq!(agent.finish(call).await?, 1234);
        assert!(agent.is_idle());

        // Two streams have ended. The guest heard of it with an event and at
        // once.
        let mut agent = Agent::new(&component).await?;
        agent.start("read", 1, 3 + 16 * 5)?;
        agent.start("late", 2, 3 + 16 * 6)?;
        agent.settle().await?;
        agent.host.2.send(2, &[3]);
        agent.host.2.end(2);
        agent.complete(20, 0).await?;
        agent.host.2.send(1, &[1, 2]);
        agent.host.2.end(1);
        agent.settle().await?;
        let image = agent.capture()?;
        let states: Vec<_> = image.tasks.host_ends.iter().map(|end| end.state).collect();
        assert_eq!(states, [HostEndState::ReadableDone; 2]);
        let mut agent = Agent::restore(&component, &image, &[6, 5]).await?;
        let read = agent.start("read", 0, 0)?;
        let late = agent.start("late", 0, 0)?;
        agent.settle().await?;
        agent.complete(5, 0).await?;
        agent.complete(6, 0).await?;
        assert_eq!(agent.finish(read).await?, 12);
        assert_eq!(agent.finish(late).await?, 3);
        assert!(agent.is_idle());

        // The guest has written the value of a future.
        let (mut agent, _) = waiting(&component, "give", 1, 2).await?;
        agent.host.2.open(1);
        agent.complete(10, 0).await?;
        assert_eq!(agent.host.2.written(), [(1, 7)]);
        let image = agent.capture()?;
        assert_eq!(image.tasks.host_ends[0].state, HostEndState::WritableDone);
        let (mut agent, call) = continued(&component, &image, &[77], "give").await?;
        agent.settle().await?;
        agent.complete(77, 0).await?;
        assert_eq!(agent.finish(call).await?, 50);
        assert_eq!(agent.host.2.written(), [], "the value is not sent again");
        assert!(agent.is_idle());
        Ok(())
    }

    /// The guest keeps the future of `consume-body` like this while it reads.
    #[tokio::test]
    async fn a_future_that_the_guest_has_not_written_is_carried() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        for id in [1, 51] {
            let (mut agent, _) = waiting(&component, "give", id, 0).await?;
            let image = agent.capture()?;
            assert_eq!(
                image.tasks.host_ends[0].state,
                HostEndState::Writable { pending: None }
            );
            let (mut agent, call) = continued(&component, &image, &[id * 10], "give").await?;
            agent.settle().await?;
            agent.host.2.open(id);
            agent.complete(id * 10, 0).await?;
            assert_eq!(agent.finish(call).await?, 50);
            assert_eq!(agent.host.2.written(), [(id, 7)]);
            assert!(agent.is_idle());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_waiting_write_goes_to_the_new_consumer_once() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        // (export, second parameter, result, what the host gets)
        let cases = [
            ("write", 3, 3 << 4, vec![1, 2, 3]),
            ("give", 1, 100, vec![7]),
        ];
        for (name, n, result, items) in cases {
            for id in [1, 51] {
                let items: Vec<_> = items.iter().map(|item| (id, *item)).collect();
                let starts = if id == 1 {
                    vec![]
                } else {
                    vec![format!("write {id}")]
                };
                for ready_at_once in [true, false] {
                    let (mut agent, call) = waiting(&component, name, id, n).await?;
                    assert_eq!(agent.host.2.take_log(), starts);
                    let image = agent.capture()?;
                    assert!(matches!(
                        image.tasks.host_ends[0].state,
                        HostEndState::Writable { pending: Some(_) }
                    ));

                    let (mut copy, copy_call) = continued(&component, &image, &[], name).await?;
                    assert_eq!(copy.host.2.take_log(), [""; 0]);
                    if !ready_at_once {
                        copy.settle().await?;
                        assert_eq!(copy.capture()?.tasks, image.tasks);
                    }
                    copy.host.2.open(id);
                    assert_eq!(copy.finish(copy_call).await?, result, "{name}");
                    assert_eq!(copy.host.2.written(), items);
                    assert_eq!(copy.host.2.take_log(), starts);
                    assert!(copy.is_idle());

                    assert_eq!(agent.host.2.written(), []);
                    agent.host.2.open(id);
                    assert_eq!(agent.finish(call).await?, result);
                    assert_eq!(agent.host.2.written(), items);
                }
            }
        }
        Ok(())
    }

    /// The bindings of `wit-bindgen` leave such a write when they drop a future
    /// that has no value yet.
    #[tokio::test]
    async fn a_write_that_outlives_its_task_is_carried_without_tasks() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let (mut agent, call) = waiting(&component, "leave-write", 1, 3).await?;
        assert_eq!(agent.finish(call).await?, 1);
        let image = agent.capture()?;
        assert!(image.tasks.tasks.is_empty());
        let mut agent = Agent::restore(&component, &image, &[]).await?;
        agent.settle().await?;
        assert_eq!(agent.capture()?.tasks, image.tasks);
        agent.host.2.open(1);
        agent.settle().await?;
        assert_eq!(agent.host.2.written(), [(1, 1), (1, 2), (1, 3)]);
        assert!(agent.refusal().contains("undelivered event"));
        Ok(())
    }

    #[tokio::test]
    async fn a_reader_that_the_host_has_not_piped_is_carried() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let (mut agent, _) = waiting(&component, "give", 30, 1).await?;
        let image = agent.capture()?;
        assert_eq!(image.locals.host_ends, [Some(30)]);
        let (mut agent, call) = continued(&component, &image, &[], "give").await?;
        agent.settle().await?;
        let again = agent.capture()?;
        assert_eq!(again.tasks, image.tasks);
        // A write that started before the pipe is different from one after it.
        let ends = agent.host.2.clone();
        ends.pipe_kept(&mut agent.store, 30)?;
        agent.settle().await?;
        assert!(agent.refusal().contains("before the host piped"));
        ends.open(30);
        assert_eq!(agent.finish(call).await?, 100);
        assert_eq!(ends.written(), [(30, 7)]);

        // The embedder may also close the reader. The guest gets to know.
        let mut agent = Agent::without_tasks(&component, &image).await?;
        let end = image.tasks.host_ends[0]
            .consume_future(&mut agent.store, |store, mut reader: FutureReader<u32>| {
                reader.close(store)
            });
        agent.restore_with(&image, vec![], vec![end])?;
        let call = agent.start("give", 0, 0)?;
        assert_eq!(agent.finish(call).await?, 101);
        assert!(agent.is_idle());
        Ok(())
    }

    #[tokio::test]
    async fn the_embedder_carries_what_only_the_host_holds() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        // Number 1 is piped, and the host keeps the reader of number 30.
        let mut agent = Agent::new(&component).await?;
        agent.start("pair", 30, 0)?;
        agent.start("pair", 1, 0)?;
        agent.settle().await?;
        let image = agent.capture()?;
        assert_eq!(image.locals.host_pairs, [1, 30]);
        assert!(image.tasks.host_ends.is_empty());
        // A consumer that has the value but does not take it yet is no
        // different.
        agent.host.2.resolve(1, 5);
        agent.settle().await?;
        assert_eq!(agent.capture()?.locals.host_pairs, [1, 30]);
        agent.host.2.open(1);
        agent.settle().await?;
        assert_eq!(agent.capture()?.locals.host_pairs, [30]);

        let (mut agent, _) = waiting(&component, "pair", 100, 0).await?;
        let refusal = agent.refusal();
        assert!(refusal.contains("has no identifier"), "{refusal}");
        Ok(())
    }

    #[tokio::test]
    async fn a_future_with_both_ends_in_the_guest_is_carried() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("get", 0, 0)?;
        agent.start("put", 4, 0)?;
        agent.settle().await?;
        let image = agent.capture()?;
        assert!(matches!(image.tasks.streams[0].ty, TransmitType::Future(_)));
        let mut agent = Agent::restore(&component, &image, &[4]).await?;
        let get = agent.start("get", 0, 0)?;
        agent.start("put", 0, 0)?;
        agent.settle().await?;
        assert_eq!(agent.capture()?.tasks, image.tasks);
        agent.complete(4, 99).await?;
        assert_eq!(agent.finish(get).await?, 99);
        assert!(agent.is_idle());
        Ok(())
    }

    #[tokio::test]
    async fn no_producer_is_polled_before_the_last_host_call_has_started() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let mut agent = Agent::new(&component).await?;
        for (name, id, n) in [("read", 1, 3), ("write", 51, 3), ("late", 2, 3)] {
            agent.start(name, id, n)?;
        }
        agent.settle().await?;
        let image = agent.capture()?;
        let mut agent = Agent::without_tasks(&component, &image).await?;
        let ends = agent.host.2.clone();
        let (host, log) = (agent.host.clone(), ends.clone());
        let call = image.tasks.calls[0].reissue_concurrent(
            &mut agent.store,
            move |_| {
                log.log("before".into());
                Ok(())
            },
            move |_: &Accessor<()>| Box::pin(host.call(20)),
        );
        let host_ends = ends.restore(&mut agent.store, &image);
        agent.restore_with(&image, vec![call], host_ends)?;
        ends.send(1, &[1]);
        agent.start("read", 0, 0)?;
        agent.start("write", 0, 0)?;
        agent.settle().await?;
        assert_eq!(ends.take_log(), [""; 0], "a task is missing");
        agent.start("late", 0, 0)?;
        agent.settle().await?;
        assert_eq!(ends.take_log(), ["write 51", "before", "poll 1"]);
        Ok(())
    }

    #[tokio::test]
    async fn host_ends_that_an_image_would_lose_are_refused() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let cases = [
            ("read", 100, 3, "has no identifier"),
            ("await", 100, 0, "has no identifier"),
            ("write", 100, 3, "has no identifier"),
            ("give", 100, 0, "has no identifier"),
            ("cancel", 9, 0, "cancelled"),
            ("twins", 40, 0, "name the same end"),
            ("write", 8, 3, "partly complete"),
            ("leave-read", 1, 0, "a task that has exited"),
        ];
        for (name, id, n, message) in cases {
            let (mut agent, _) = waiting(&component, name, id, n).await?;
            let refusal = agent.refusal();
            assert!(refusal.contains(message), "{name} {id}: {refusal}");
        }

        // A read has completed, but no task waits for its event.
        let (mut agent, call) = waiting(&component, "leave-read", 1, 0).await?;
        agent.finish(call).await?;
        agent.host.2.send(1, &[1]);
        agent.settle().await?;
        let refusal = agent.refusal();
        assert!(refusal.contains("undelivered event"), "{refusal}");
        Ok(())
    }

    /// The value of a future of `wasi:http` can have strings, for which the
    /// runtime calls `realloc` as the task that reads.
    #[tokio::test]
    async fn a_waiting_read_gets_a_value_that_needs_realloc() -> Result<()> {
        const TEXTS: &str = r#"
(component
  (type $text (future string))
  (import "text-of" (func $text-of (result $text)))
  (core module $memory
    (memory (export "mem") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      ;; The bytes go to a page that the capture did not have.
      (if (i32.eq (memory.size) (i32.const 1))
        (then (drop (memory.grow (i32.const 1)))))
      (i32.const 65536)))
  (core instance $memory (instantiate $memory))
  (core func $text-of (canon lower (func $text-of)))
  (core func $read (canon future.read $text async
    (memory (core memory $memory "mem")) (realloc (core func $memory "realloc"))))
  (core func $drop (canon future.drop-readable $text))
  (core func $return (canon task.return (result u32)))
  (core func $set.new (canon waitable-set.new))
  (core func $join (canon waitable.join))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "text-of" (func $text-of (result i32)))
    (import "" "read" (func $read (param i32 i32) (result i32)))
    (import "" "drop" (func $drop (param i32)))
    (import "" "return" (func $return (param i32)))
    (import "" "set.new" (func $set.new (result i32)))
    (import "" "join" (func $join (param i32 i32)))
    (func (export "run") (param i32 i32) (result i32)
      (local $f i32) (local $set i32)
      (local.set $f (call $text-of))
      (local.set $set (call $set.new))
      (if (i32.ne (call $read (local.get $f) (i32.const 16)) (i32.const -1))
        (then unreachable))
      (call $join (local.get $f) (local.get $set))
      (i32.or (i32.shl (local.get $set) (i32.const 4)) (i32.const 2)))
    ;; Returns 100 times the length plus the last byte.
    (func (export "cb") (param i32) (param $f i32) (param i32) (result i32)
      (call $drop (local.get $f))
      (call $return
        (i32.add
          (i32.mul (i32.load (i32.const 20)) (i32.const 100))
          (i32.load8_u
            (i32.sub
              (i32.add (i32.load (i32.const 16)) (i32.load (i32.const 20)))
              (i32.const 1)))))
      (i32.const 0)))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $memory "mem"))
    (export "text-of" (func $text-of))
    (export "read" (func $read))
    (export "drop" (func $drop))
    (export "return" (func $return))
    (export "set.new" (func $set.new))
    (export "join" (func $join))))))
  (func (export "run") async (param "id" u32) (param "n" u32) (result u32)
    (canon lift (core func $i "run") async (callback (core func $i "cb")))))
"#;
        let component = Component::new(&engine()?, TEXTS)?;
        let (mut agent, _) = waiting(&component, "run", 0, 0).await?;
        let image = agent.capture()?;
        let mut agent = Agent::without_tasks(&component, &image).await?;
        let text = async { wasmtime::error::Ok("abc1".to_string()) };
        let end = image.tasks.host_ends[0].produce_future(&mut agent.store, text, |_, _| Ok(()));
        agent.restore_with(&image, vec![], vec![end])?;
        let call = agent.start("run", 0, 0)?;
        assert_eq!(agent.finish(call).await?, 400 + u32::from(b'1'));
        Ok(())
    }

    #[tokio::test]
    async fn items_that_the_host_has_produced_and_the_guest_not_read_are_refused() -> Result<()> {
        // The guest reads one byte and then waits for a host call.
        let text = ENDS.replace(
            r#"(call $pump (local.get $b)))
    (func (export "late")"#,
            r#"(call $wait-call (local.get $b) (i32.const 6)))
    (func (export "late")"#,
        );
        assert_ne!(text, ENDS);
        let component = Component::new(&engine()?, text)?;
        for (items, message) in [(vec![1], None), (vec![1, 2, 3], Some("produced 2 item(s)"))] {
            let (mut agent, _) = waiting(&component, "read", 1, 1).await?;
            agent.host.2.send(1, &items);
            agent.settle().await?;
            assert_eq!(agent.host.ids(), [6]);
            match message {
                None => drop(agent.capture()?),
                Some(message) => {
                    let refusal = agent.refusal();
                    assert!(refusal.contains(message), "{refusal}");
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn wrong_host_ends_are_refused_before_anything_changes() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("read", 1, 3)?;
        agent.start("give", 2, 1)?;
        agent.settle().await?;
        let image = agent.capture()?;
        let good = &image.tasks;
        let (read, write) = (good.host_ends[0], good.host_ends[1]);
        assert!(matches!(read.ty, TransmitType::Stream(_)));
        assert!(matches!(write.ty, TransmitType::Future(_)));

        // Host's parts that do not fit the good image.
        let mut other = Agent::new(&component).await?;
        for what in [
            "none",
            "type of a read",
            "type of a write",
            "kind",
            "direction",
            "store",
        ] {
            let mut agent = Agent::without_tasks(&component, &image).await?;
            let ends = agent.host.2.clone();
            let mut host_ends = ends.restore(&mut agent.store, &image);
            let store = &mut agent.store;
            let value = async { wasmtime::error::Ok(1u32) };
            match what {
                "none" => drop(host_ends.pop()),
                "type of a read" => {
                    host_ends[0] = read.produce_stream(store, vec![1u16], |_, _| Ok(()))
                }
                "type of a write" => {
                    host_ends[1] = write.consume_future(store, |_, _: FutureReader<u8>| Ok(()))
                }
                "kind" => host_ends[0] = read.produce_future(store, value, |_, _| Ok(())),
                "direction" => host_ends[1] = write.produce_future(store, value, |_, _| Ok(())),
                "store" => host_ends = ends.restore(&mut other.store, &image),
                _ => bail!("unknown case"),
            }
            let result = agent.restore_with(&image, vec![], host_ends);
            assert!(result.is_err(), "{what}");
            assert!(agent.is_idle(), "{what}");
            let host_ends = ends.restore(&mut agent.store, &image);
            agent.restore_with(&image, vec![], host_ends)?;
        }

        // Images that do not fit the instance.
        let mut bad: Vec<(&str, SuspendedImage)> = Vec::new();
        let mut add = |what, change: &dyn Fn(&mut SuspendedImage)| {
            let mut image = good.clone();
            change(&mut image);
            assert_ne!(&image, good, "{what}");
            bad.push((what, image));
        };
        fn pending_read(image: &mut SuspendedImage) -> &mut StreamReadImage {
            match &mut image.host_ends[0].state {
                HostEndState::Readable { pending } => pending.as_mut().unwrap(),
                state => panic!("{state:?}"),
            }
        }
        fn pending_write(image: &mut SuspendedImage) -> &mut StreamWriteImage {
            match &mut image.host_ends[1].state {
                HostEndState::Writable { pending } => pending.as_mut().unwrap(),
                state => panic!("{state:?}"),
            }
        }
        for wrong in [1000, u32::MAX] {
            add("instance", &|i| i.host_ends[0].instance = wrong);
            add("handle", &|i| i.host_ends[0].end.handle = wrong);
            add("set", &|i| i.host_ends[0].end.set = Some(wrong));
            add("stream type", &|i| {
                i.host_ends[0].ty = TransmitType::Stream(wrong)
            });
            add("future type", &|i| {
                i.host_ends[1].ty = TransmitType::Future(wrong)
            });
            add("task", &|i| pending_read(i).task = wrong);
            add("options of a read", &|i| pending_read(i).options = wrong);
            add("options of a write", &|i| pending_write(i).options = wrong);
        }
        for wrong in [65534, 65536, u32::MAX] {
            add("address of a read", &|i| pending_read(i).address = wrong);
            add("address of a write", &|i| pending_write(i).address = wrong);
        }
        for wrong in [0, 2, u32::MAX] {
            add("length of a write", &|i| pending_write(i).count = wrong);
        }
        add("length of a read", &|i| pending_read(i).count = 1 << 28);
        add("an end twice", &|i| i.host_ends.push(i.host_ends[0]));
        for (what, tasks) in bad {
            let mut agent = Agent::without_tasks(&component, &image).await?;
            let ends = agent.host.2.clone();
            let bad = Image {
                locals: SuspendedLocals {
                    contexts: image.locals.contexts.clone(),
                    host_ends: vec![Some(1); tasks.host_ends.len()],
                    ..Default::default()
                },
                tasks,
                ..image.clone()
            };
            let host_ends = ends.restore(&mut agent.store, &bad);
            assert!(
                agent.restore_with(&bad, vec![], host_ends).is_err(),
                "{what}"
            );
            assert!(agent.is_idle(), "{what}");
            let handles = agent.instance.capture_handle_tables(&mut agent.store)?;
            assert_eq!(handles, image.handles, "{what}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_unsettled_cancel_of_a_write_is_refused() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let (mut agent, call) = waiting(&component, "cancel-write", 7, 3).await?;
        let refusal = agent.refusal();
        assert!(refusal.contains("the write of handle"), "{refusal}");
        assert!(refusal.contains("is cancelled"), "{refusal}");
        agent.host.2.open(7);
        assert_eq!(agent.finish(call).await? >> 4, 3);
        assert_eq!(agent.host.2.written(), [(7, 1), (7, 2), (7, 3)]);
        Ok(())
    }

    #[tokio::test]
    async fn a_consumer_that_is_gone_behind_an_interceptor_is_refused() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let (mut agent, call) = waiting(&component, "write", 60, 2 + 16 * 5).await?;
        agent.capture()?;
        agent.host.2.open(60);
        agent.settle().await?;
        assert_eq!(agent.host.ids(), [5], "the first write has completed");
        let refusal = agent.refusal();
        assert!(refusal.contains("the consumer of handle"), "{refusal}");
        // The refused capture changed nothing: the second write works.
        agent.complete(5, 0).await?;
        assert_eq!(agent.finish(call).await?, 2 << 4);
        assert_eq!(agent.host.2.written(), [(60, 1), (60, 2), (60, 1), (60, 2)]);
        assert!(agent.is_idle());
        Ok(())
    }

    /// Returns another reader of the end of `reader`.
    fn alias(
        mut store: StoreContextMut<'_, ()>,
        reader: &mut StreamReader<u8>,
    ) -> Result<StreamReader<u8>> {
        let spare = StreamReader::new(&mut store, vec![0u8])?;
        let any = std::mem::replace(reader, spare).try_into_stream_any(&mut store)?;
        std::mem::replace(reader, StreamReader::try_from_stream_any(any.clone())?)
            .close(&mut store)?;
        StreamReader::try_from_stream_any(any)
    }

    #[tokio::test]
    async fn configure_must_leave_its_reader_in_place() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let (mut agent, _) = waiting(&component, "read", 1, 3).await?;
        let image = agent.capture()?;
        for what in [
            "nothing",
            "close",
            "replace",
            "pipe",
            "close alias",
            "same id",
        ] {
            let mut agent = Agent::without_tasks(&component, &image).await?;
            let ends = agent.host.2.clone();
            let end = image.tasks.host_ends[0].produce_stream(
                &mut agent.store,
                ends.producer(1),
                move |mut store, reader| {
                    match what {
                        "nothing" => {}
                        "close" => reader.close(store)?,
                        "replace" => *reader = StreamReader::new(store, vec![7u8])?,
                        "pipe" => {
                            alias(store.as_context_mut(), reader)?.pipe(store, ends.gate(1))?
                        }
                        "close alias" => alias(store.as_context_mut(), reader)?.close(store)?,
                        // The store reuses the ids of a closed reader.
                        "same id" => {
                            let id = format!("{reader:?}");
                            for _ in 0..10 {
                                reader.close(&mut store)?;
                                *reader = StreamReader::new(&mut store, vec![7u8])?;
                                if format!("{reader:?}") == id {
                                    return Ok(());
                                }
                            }
                            bail!("the id did not come back");
                        }
                        _ => bail!("unknown case"),
                    }
                    Ok(())
                },
            );
            let result = agent.restore_with(&image, vec![], vec![end]);
            if what == "nothing" {
                result?;
                continue;
            }
            let error = result.unwrap_err().to_string();
            assert!(error.contains("closed, piped"), "{what}: {error}");
            assert!(agent.start("read", 0, 0).is_err(), "{what}");
        }

        // The same check for a future.
        let (mut agent, _) = waiting(&component, "await", 1, 0).await?;
        let image = agent.capture()?;
        let mut agent = Agent::without_tasks(&component, &image).await?;
        let producer = agent.host.2.future_producer(1);
        let end =
            image.tasks.host_ends[0].produce_future(&mut agent.store, producer, |s, r| r.close(s));
        let error = agent.restore_with(&image, vec![], vec![end]).unwrap_err();
        assert!(error.to_string().contains("closed, piped"), "{error}");
        Ok(())
    }

    /// The first end has no waiting read, so nothing after the restore would
    /// notice that its reader is gone.
    #[tokio::test]
    async fn a_later_closure_cannot_take_an_earlier_reader() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        // The second end has a `configure` or an `accept`.
        for (second, id, calls) in [("late", 2, &[10, 20][..]), ("write", 51, &[10])] {
            let mut agent = Agent::new(&component).await?;
            agent.start("late", 1, 3)?;
            agent.start(second, id, 3)?;
            agent.settle().await?;
            let image = agent.capture()?;
            assert_eq!(image.locals.host_ends, [Some(1), Some(id.into())]);
            assert_eq!(image.tasks.host_ends[0].state, readable(None));
            for what in ["nothing", "close", "pipe"] {
                let mut agent = Agent::without_tasks(&component, &image).await?;
                let ends = agent.host.2.clone();
                let kept = Arc::new(Mutex::new(None));
                let keep = kept.clone();
                let [first, last] = image.tasks.host_ends[..] else {
                    bail!("not two ends");
                };
                let first = first.produce_stream(
                    &mut agent.store,
                    ends.producer(1),
                    move |store, reader| {
                        *keep.lock().unwrap() = Some(alias(store, reader)?);
                        Ok(())
                    },
                );
                let sink = ends.clone();
                let take = move |store: StoreContextMut<'_, ()>| {
                    let mut reader = kept.lock().unwrap().take().unwrap();
                    match what {
                        "close" => reader.close(store),
                        "pipe" => reader.pipe(store, sink.gate(1)),
                        _ => Ok(()),
                    }
                };
                let last = if second == "late" {
                    last.produce_stream(&mut agent.store, ends.producer(id), move |store, _| {
                        take(store)
                    })
                } else {
                    let ends = ends.clone();
                    last.consume_stream(&mut agent.store, move |mut store, reader| {
                        take(store.as_context_mut())?;
                        ends.sink(store, id, reader)
                    })
                };
                let reissued = image.tasks.calls.iter().zip(calls);
                let reissued = reissued
                    .map(|(call, id)| agent.reissue(call, *id))
                    .collect();
                let result = agent.restore_with(&image, reissued, vec![first, last]);
                if what == "nothing" {
                    result?;
                    agent.start("late", 0, 0)?;
                    continue;
                }
                let error = result.expect_err(&format!("{second} {what}")).to_string();
                assert!(error.contains("closed, piped"), "{second} {what}: {error}");
                agent.assert_restore_failed(&["late"]);
            }
        }
        Ok(())
    }

    /// Without tasks the writes start in the restore, after the other closures.
    #[tokio::test]
    async fn an_interceptor_cannot_take_a_restored_reader() -> Result<()> {
        let text = ENDS.replace(
            "(drop (call $read-one (local.get $id)))",
            "(drop (call $open (local.get $id) (i32.const 1)))",
        );
        assert_ne!(text, ENDS);
        let component = Component::new(&engine()?, text)?;
        let mut agent = Agent::new(&component).await?;
        for (name, id) in [("leave-read", 1), ("leave-write", 51)] {
            let call = agent.start(name, id, 3)?;
            agent.finish(call).await?;
        }
        agent.settle().await?;
        let image = agent.capture()?;
        assert!(image.tasks.tasks.is_empty());
        for close in [false, true] {
            let mut agent = Agent::without_tasks(&component, &image).await?;
            let ends = agent.host.2.clone();
            let kept = Arc::new(Mutex::new(None));
            let keep = kept.clone();
            let [read, write] = image.tasks.host_ends[..] else {
                bail!("not two ends");
            };
            let host_ends = vec![
                read.produce_stream(&mut agent.store, ends.producer(1), move |store, reader| {
                    *keep.lock().unwrap() = Some(alias(store, reader)?);
                    Ok(())
                }),
                write.consume_stream(
                    &mut agent.store,
                    move |mut store, mut reader: StreamReader<u8>| {
                        let on_write = OnWrite(move |store: StoreContextMut<'_, ()>| {
                            let mut reader = kept.lock().unwrap().take().unwrap();
                            if close { reader.close(store) } else { Ok(()) }
                        });
                        reader.intercept_guest_writes(&mut store, on_write)?;
                        reader.pipe(store, ends.gate(51))
                    },
                ),
            ];
            let result = agent.restore_with(&image, vec![], host_ends);
            if !close {
                result?;
                continue;
            }
            let error = result.unwrap_err().to_string();
            assert!(error.contains("closed, piped"), "{error}");
            agent.assert_restore_failed(&["read"]);
        }
        Ok(())
    }

    /// Two writes have outlived their tasks, so they start in the restore.
    #[tokio::test]
    async fn a_write_that_cannot_start_fails_a_restore_without_tasks() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let mut agent = Agent::new(&component).await?;
        for id in [51, 52] {
            let call = agent.start("leave-write", id, 3)?;
            agent.finish(call).await?;
        }
        agent.settle().await?;
        let image = agent.capture()?;
        assert!(image.tasks.tasks.is_empty());
        for what in ["nothing", "error", "poison"] {
            let mut agent = Agent::without_tasks(&component, &image).await?;
            let ends = agent.host.2.clone();
            let func = agent.instance.get_func(&mut agent.store, "read").unwrap();
            let mut host_ends = ends.restore(&mut agent.store, &image);
            host_ends[1] = image.tasks.host_ends[1].consume_stream(
                &mut agent.store,
                move |mut store, mut reader: StreamReader<u8>| {
                    let on_write = OnWrite(move |store: StoreContextMut<'_, ()>| match what {
                        "error" => bail!("no such write"),
                        "poison" => {
                            // The interceptor does not report this failure.
                            let args = [Val::U32(0), Val::U32(0)];
                            let mut results = [Val::U32(0)];
                            let result = func.start_call_concurrent(store, &args, &mut results);
                            assert!(result.is_err());
                            Ok(())
                        }
                        _ => Ok(()),
                    });
                    reader.intercept_guest_writes(&mut store, on_write)?;
                    reader.pipe(store, ends.gate(52))
                },
            );
            let result = agent.restore_with(&image, vec![], host_ends);
            assert_eq!(agent.host.2.take_log(), ["write 51"], "{what}");
            if what == "nothing" {
                result?;
                continue;
            }
            let error = result.expect_err(what).to_string();
            let expected = if what == "error" {
                "no such write"
            } else {
                "poisoned"
            };
            assert!(error.contains(expected), "{what}: {error}");
            agent.assert_restore_failed(&["read", "write", "get"]);
        }
        Ok(())
    }

    /// Keeps a stream or future that it gets.
    const HOLDER: &str = r#"
(component
  (core module $m (func (export "keep") (param i32)))
  (core instance $i (instantiate $m))
  (type $bytes (stream u8))
  (type $value (future u32))
  (func (export "keep-stream") (param "s" $bytes) (canon lift (core func $i "keep")))
  (func (export "keep-future") (param "f" $value) (canon lift (core func $i "keep"))))
"#;

    #[tokio::test]
    async fn a_reader_in_another_instance_is_not_an_end_of_the_host() -> Result<()> {
        let engine = engine()?;
        let component = Component::new(&engine, ENDS)?;
        let (mut agent, _) = waiting(&component, "give", 30, 0).await?;
        agent.capture()?;
        let holder = Component::new(&engine, HOLDER)?;
        let holder = Linker::new(&engine)
            .instantiate_async(&mut agent.store, &holder)
            .await?;
        let keep =
            holder.get_typed_func::<(FutureReader<u32>,), ()>(&mut agent.store, "keep-future")?;
        let reader = agent.host.2.0.lock().unwrap().kept.pop().unwrap();
        keep.call_async(&mut agent.store, (reader,)).await?;
        let refusal = agent.refusal();
        assert!(refusal.contains("2 component instances"), "{refusal}");
        Ok(())
    }

    /// Allows memories of up to 1 MiB.
    struct SmallMemories;

    impl ResourceLimiter for SmallMemories {
        fn memory_growing(
            &mut self,
            _: usize,
            desired: usize,
            _: Option<usize>,
            _: MemoryKind,
        ) -> Result<bool> {
            Ok(desired <= 1 << 20)
        }

        fn table_growing(&mut self, _: usize, _: usize, _: Option<usize>) -> Result<bool> {
            Ok(true)
        }
    }

    #[tokio::test]
    async fn a_failed_instantiation_does_not_prevent_a_capture() -> Result<()> {
        let engine = engine()?;
        let component = Component::new(&engine, ENDS)?;
        let (mut agent, _) = waiting(&component, "read", 1, 3).await?;
        let expected = agent.capture()?;

        let large = Component::new(
            &engine,
            "(component (core module $m (memory 100)) (core instance (instantiate $m)))",
        )?;
        let host = Host::default();
        let mut store = Store::new(&engine, ());
        store.limiter(|_| Box::leak(Box::new(SmallMemories)));
        let failed = Linker::new(&engine)
            .instantiate_async(&mut store, &large)
            .await;
        let error = format!("{:#}", failed.err().unwrap());
        assert!(error.contains("memory"), "{error}");
        let instance = linker(&engine, &host)?
            .instantiate_async(&mut store, &component)
            .await?;
        let mut agent = Agent {
            store,
            instance,
            host,
        };
        agent.start("read", 1, 3)?;
        agent.settle().await?;
        let image = agent.capture()?;
        assert_eq!(image.tasks, expected.tasks);
        assert_eq!(image.handles, expected.handles);
        Ok(())
    }

    #[tokio::test]
    async fn a_closure_cannot_give_a_restored_reader_to_another_instance() -> Result<()> {
        let engine = engine()?;
        let component = Component::new(&engine, SYNC_ENDS)?;
        let holder = Component::new(&engine, HOLDER)?;
        let mut agent = Agent::sync(&component)?;
        agent.start("wait", 1, 0)?;
        agent.start("wait", 2, 0)?;
        agent.settle().await?;
        let image = agent.capture()?;
        // The other instance gives its first handle the same number.
        assert_eq!(image.tasks.host_ends[0].end.handle, 1);
        for giver in [0, 1] {
            let mut agent = Agent::sync(&component)?.with_state(&image)?;
            let ends = agent.host.2.clone();
            let holder = Linker::new(&engine).instantiate(&mut agent.store, &holder)?;
            let keep = holder
                .get_typed_func::<(StreamReader<u8>,), ()>(&mut agent.store, "keep-stream")?;
            let kept = Arc::new(Mutex::new(None));
            let host_ends = (0..2)
                .map(|i| {
                    let kept = kept.clone();
                    image.tasks.host_ends[i].produce_stream(
                        &mut agent.store,
                        ends.producer(1),
                        move |mut store, reader| {
                            if i == 0 {
                                let alias = alias(store.as_context_mut(), reader)?;
                                *kept.lock().unwrap() = Some(alias);
                            }
                            if i == giver {
                                let reader = kept.lock().unwrap().take().unwrap();
                                keep.call(store, (reader,))?;
                            }
                            Ok(())
                        },
                    )
                })
                .collect();
            let result = agent.restore_with(&image, vec![], host_ends);
            let error = result.expect_err(&format!("closure {giver}")).to_string();
            assert!(error.contains("closed, piped"), "{error}");
            agent.assert_restore_failed(&["wait"]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_restore_runs_nothing_and_refuses_every_call() -> Result<()> {
        let component = Component::new(&engine()?, ENDS)?;
        let mut agent = Agent::new(&component).await?;
        agent.start("read", 1, 3)?;
        agent.start("write", 51, 3)?;
        agent.start("late", 2, 3)?;
        agent.start("write", 52, 3)?;
        agent.settle().await?;
        let image = agent.capture()?;
        assert_eq!(
            image.locals.host_ends,
            [Some(1), Some(51), Some(2), Some(52)]
        );
        // The third end has a `configure`, the last one an `accept`.
        for failing in [2, 3] {
            let mut agent = Agent::without_tasks(&component, &image).await?;
            let ends = agent.host.2.clone();
            let mut host_ends = ends.restore(&mut agent.store, &image);
            let end = image.tasks.host_ends[failing];
            let store = &mut agent.store;
            host_ends[failing] = if failing == 2 {
                end.produce_stream(store, vec![1u8], |_, _| bail!("no such end"))
            } else {
                end.consume_stream(store, |_, _: StreamReader<u8>| bail!("no such end"))
            };
            let call = agent.reissue(&image.tasks.calls[0], 20);
            let error = agent
                .restore_with(&image, vec![call], host_ends)
                .unwrap_err();
            assert!(error.to_string().contains("no such end"), "{error}");

            // The earlier ends could transfer at once.
            ends.send(1, &[1]);
            ends.open(51);
            for name in ["read", "write", "late", "write", "get"] {
                let error = agent.start(name, 0, 0).err().unwrap().to_string();
                assert!(error.contains("restore of the instance"), "{error}");
            }
            agent.settle().await?;
            assert_eq!(ends.take_log(), [""; 0]);
            assert_eq!(ends.written(), []);
            assert_eq!(agent.host.ids(), [0u32; 0]);
            let core = capture(&mut agent.store, &agent.instance);
            for (now, then) in core.iter().zip(&*image.core) {
                assert!(now.memories == then.memories);
            }
            let refusal = agent.refusal();
            assert!(refusal.contains("has failed"), "{refusal}");
            assert!(!agent.is_idle());
        }
        Ok(())
    }

    /// `wait(id, m)` waits for a read of stream `id` (`m` = 0) or a write to it
    /// (`m` = 1), and returns the code of the event. `poke` changes the memory.
    const SYNC_ENDS: &str = r#"
(component
  (type $bytes (stream u8))
  (import "source" (func $source (param "id" u32) (result $bytes)))
  (import "sink" (func $sink (param "id" u32) (param "s" $bytes)))
  (core module $memory (memory (export "mem") 1))
  (core instance $memory (instantiate $memory))
  (core func $source (canon lower (func $source)))
  (core func $sink (canon lower (func $sink)))
  (core func $return (canon task.return (result u32)))
  (core func $set.new (canon waitable-set.new))
  (core func $join (canon waitable.join))
  (core func $new (canon stream.new $bytes))
  (core func $read (canon stream.read $bytes async (memory (core memory $memory "mem"))))
  (core func $write (canon stream.write $bytes async (memory (core memory $memory "mem"))))
  (core module $m
    (import "" "mem" (memory 1))
    (import "" "source" (func $source (param i32) (result i32)))
    (import "" "sink" (func $sink (param i32 i32)))
    (import "" "return" (func $return (param i32)))
    (import "" "set.new" (func $set.new (result i32)))
    (import "" "join" (func $join (param i32 i32)))
    (import "" "new" (func $new (result i64)))
    (import "" "read" (func $read (param i32 i32 i32) (result i32)))
    (import "" "write" (func $write (param i32 i32 i32) (result i32)))
    (func (export "wait") (param $id i32) (param $mode i32) (result i32)
      (local $end i32) (local $ends i64) (local $code i32) (local $set i32)
      (if (local.get $mode)
        (then
          (local.set $ends (call $new))
          (call $sink (local.get $id) (i32.wrap_i64 (local.get $ends)))
          (local.set $end (i32.wrap_i64 (i64.shr_u (local.get $ends) (i64.const 32))))
          (local.set $code (call $write (local.get $end) (i32.const 0) (i32.const 2))))
        (else
          (local.set $end (call $source (local.get $id)))
          (local.set $code (call $read (local.get $end) (i32.const 0) (i32.const 2)))))
      (if (i32.ne (local.get $code) (i32.const -1)) (then unreachable))
      (local.set $set (call $set.new))
      (call $join (local.get $end) (local.get $set))
      (i32.or (i32.shl (local.get $set) (i32.const 4)) (i32.const 2)))
    (func (export "wait-cb") (param i32 i32 i32) (result i32)
      (call $return (local.get 2))
      (i32.const 0))
    (func (export "poke") (param i32 i32) (result i32)
      (i32.store (i32.const 16) (i32.const 1))
      (i32.const 1)))
  (core instance $i (instantiate $m (with "" (instance
    (export "mem" (memory $memory "mem"))
    (export "source" (func $source))
    (export "sink" (func $sink))
    (export "return" (func $return))
    (export "set.new" (func $set.new))
    (export "join" (func $join))
    (export "new" (func $new))
    (export "read" (func $read))
    (export "write" (func $write))))))
  (func (export "wait") async (param "id" u32) (param "n" u32) (result u32)
    (canon lift (core func $i "wait") async (callback (core func $i "wait-cb"))))
  (func (export "poke") (param "id" u32) (param "n" u32) (result u32)
    (canon lift (core func $i "poke"))))
"#;

    #[tokio::test]
    async fn a_closure_of_the_restore_cannot_enter_the_instance() -> Result<()> {
        let component = Component::new(&engine()?, SYNC_ENDS)?;
        let poked = |agent: &mut Agent| {
            let state = capture(&mut agent.store, &agent.instance);
            state.iter().any(|core| {
                let mut memories = core.memories.iter();
                memories.any(|(_, bytes)| bytes[16] != 0)
            })
        };
        for mode in [0, 1] {
            let mut agent = Agent::sync(&component)?;
            agent.start("wait", 1, mode)?;
            agent.settle().await?;
            let image = agent.capture()?;
            // "wait" is the export that a continuing call would name.
            for (name, how) in [
                ("poke", "sync"),
                ("poke", "concurrent"),
                ("wait", "concurrent"),
                ("poke", "untyped"),
                ("wait", "untyped"),
            ] {
                let mut agent = Agent::sync(&component)?.with_state(&image)?;
                let f: Export = agent.instance.get_typed_func(&mut agent.store, name)?;
                let refusal = Arc::new(Mutex::new(None));
                let entered = refusal.clone();
                let enter = move |mut store: StoreContextMut<'_, ()>| {
                    let result = match how {
                        "sync" => f.call(&mut store, (0, 0)).map(drop),
                        "concurrent" => f.start_call_concurrent(&mut store, (0, 0)).map(drop),
                        _ => {
                            let args = [Val::U32(0), Val::U32(0)];
                            let mut results = [Val::U32(0)];
                            f.func()
                                .start_call_concurrent(&mut store, &args, &mut results)
                                .map(drop)
                        }
                    };
                    *entered.lock().unwrap() = Some(result);
                };
                let end = image.tasks.host_ends[0];
                let ends = agent.host.2.clone();
                let host_end = if mode == 0 {
                    end.produce_stream(&mut agent.store, ends.producer(1), move |store, _| {
                        enter(store);
                        Ok(())
                    })
                } else {
                    let ends = ends.clone();
                    end.consume_stream(&mut agent.store, move |mut store, reader| {
                        enter(store.as_context_mut());
                        ends.sink(store, 1, reader)
                    })
                };
                let restored = agent.restore_with(&image, vec![], vec![host_end]);
                let what = format!("{name} {how} {mode}");
                let result = refusal.lock().unwrap().take().unwrap();
                let error = result.err().expect(&what).to_string();
                assert!(error.contains("restore"), "{what}: {error}");
                assert!(!poked(&mut agent), "{what}");
                if how != "concurrent" {
                    // These failures poison the store, even though the closure
                    // does not report them.
                    let error = restored.expect_err(&what).to_string();
                    assert!(error.contains("poisoned"), "{what}: {error}");
                    agent.assert_restore_failed(&["wait", "poke"]);
                    continue;
                }
                restored?;
                let call = agent.start("wait", 0, 0)?;
                if mode == 0 {
                    ends.send(1, &[1, 2]);
                } else {
                    ends.open(1);
                }
                assert_eq!(agent.finish(call).await?, 2 << 4, "{what}");
                assert!(!poked(&mut agent), "{what}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn host_ends_of_two_sub_instances_are_not_mixed_up() -> Result<()> {
        let guest = ENDS.replacen("(component", "(component $ends", 1);
        let instance = |name: &str| {
            let args: String = ["call", "source", "value", "sink", "settle", "pair"]
                .iter()
                .map(|import| format!("(with \"{import}\" (func ${import}))"))
                .collect();
            format!("(instance ${name} (instantiate $ends {args}))")
        };
        let nested = format!(
            r#"
(component
  (import "call" (func $call async (param "id" u32) (result u32)))
  (import "source" (func $source (param "id" u32) (result (stream u8))))
  (import "value" (func $value (param "id" u32) (result (future u32))))
  (import "sink" (func $sink (param "id" u32) (param "s" (stream u8))))
  (import "settle" (func $settle (param "id" u32) (param "f" (future u32))))
  (import "pair" (func $pair (param "id" u32)))
  {guest}
  {}
  {}
  (export "read-a" (func $a "read"))
  (export "read-b" (func $b "read"))
  (export "write-a" (func $a "write"))
  (export "write-b" (func $b "write")))
"#,
            instance("a"),
            instance("b")
        );
        let component = Component::new(&engine()?, nested)?;
        for name in ["read", "write"] {
            let (name_a, name_b) = (format!("{name}-a"), format!("{name}-b"));
            let mut agent = Agent::new(&component).await?;
            agent.start(&name_a, 1, 2)?;
            agent.start(&name_b, 2, 3)?;
            agent.settle().await?;
            let image = agent.capture()?;
            let [a, b] = image.tasks.host_ends[..] else {
                panic!("{:?}", image.tasks.host_ends);
            };
            assert_eq!(a.end, b.end, "both instances use the same handles");
            assert_ne!(a.instance, b.instance);
            assert_eq!(image.locals.host_ends, [Some(1), Some(2)]);

            let mut agent = Agent::restore(&component, &image, &[]).await?;
            let a = agent.start(&name_a, 0, 0)?;
            let b = agent.start(&name_b, 0, 0)?;
            agent.settle().await?;
            assert_eq!(agent.capture()?.tasks, image.tasks);
            let ends = agent.host.2.clone();
            if name == "read" {
                ends.send(2, &[4, 5, 6]);
                ends.end(2);
                assert_eq!(agent.finish(b).await?, 456);
                ends.send(1, &[7, 8]);
                ends.end(1);
                assert_eq!(agent.finish(a).await?, 78);
            } else {
                ends.open(2);
                assert_eq!(agent.finish(b).await?, 3 << 4);
                assert_eq!(ends.written(), [(2, 1), (2, 2), (2, 3)]);
                ends.open(1);
                assert_eq!(agent.finish(a).await?, 2 << 4);
                assert_eq!(ends.written()[3..], [(1, 1), (1, 2)]);
            }
            assert!(agent.is_idle());
        }
        Ok(())
    }
}

//! AppleScript (and JavaScript for Automation, and Shortcuts' Run
//! AppleScript action): the dictionary in `assets/Mightty.sdef`, answered
//! through Cocoa scripting. Windows are AppKit's, given their tabs here;
//! tabs and terminals are small objects knowing only an id, so a script's
//! reference to one stays good while it moves between windows. What
//! commands do is the control socket's (`mightty_mux::handle`), so the two
//! behave alike.

use std::ffi::{CStr, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use mightty_json::Value;
use mightty_mux::{Mux, PaneId, RpcError, Status};

use crate::app::{self, TabChange};
use crate::ffi::{
    Bool, Id, NIL, NO, Sel, YES, call, class, class_addMethod, class_createInstance,
    class_replaceMethod, msg, nsstring, object_getClass, object_getIndexedIvars, register_class,
    run_on_main_with, sel, sel_getName, string_from_ns,
};

/// errAEEventFailed: the command couldn't be done.
const FAILED: isize = -10000;
/// errAENoSuchObject: what it refers to isn't there (any more).
const NO_SUCH_OBJECT: isize = -1728;
/// errAEParamMissed: a parameter it needs wasn't given.
const MISSING: isize = -1701;

const TAB: &CStr = c"MighttyScriptTab";
const TERMINAL: &CStr = c"MighttyScriptTerminal";

/// How long `run command` and the waits wait when not told, in seconds.
const RUN_WAIT: u64 = 600;
const WAIT: u64 = 60;

/// The four-character code of `down` in the `split direction` enumeration.
const DOWN: u32 = u32::from_be_bytes(*b"MgDn");

/// Makes the scripting classes and gives the app (through its delegate,
/// `delegate`) and AppKit's windows what the dictionary says they have.
/// Before the app finishes launching, so the first Apple event finds them.
pub fn install(delegate: Id) {
    // SAFETY: main thread, once; methods added match their type encodings.
    unsafe {
        let getter = get as *const c_void;
        let setter = set as *const c_void;
        let keyed = c"@@:";
        let setting = c"v@:@";
        let common = [
            (c"objectSpecifier", specifier as *const c_void, keyed),
            (c"isEqual:", equal as *const c_void, c"c@:@"),
            (c"hash", hash as *const c_void, c"Q@:"),
            (c"uniqueID", getter, keyed),
            (c"scriptTitle", getter, keyed),
            (c"setScriptTitle:", setter, setting),
            (
                c"handleCloseScriptCommand:",
                close as *const c_void,
                c"@@:@",
            ),
        ];
        let mut methods = common.to_vec();
        for key in [
            c"scriptIndex",
            c"scriptColor",
            c"scriptSelected",
            c"scriptFocusedTerminal",
            c"scriptWindow",
            c"scriptTerminals",
        ] {
            methods.push((key, getter, keyed));
        }
        methods.push((c"setScriptColor:", setter, setting));
        methods.push((c"setScriptSelected:", setter, setting));
        methods.push((
            c"valueInScriptTerminalsWithUniqueID:",
            terminal_with_id as *const c_void,
            c"@@:@",
        ));
        register_class(TAB, c"NSObject", &methods);

        let mut methods = common.to_vec();
        for key in [
            c"scriptDirectory",
            c"scriptCommand",
            c"scriptBusy",
            c"scriptExited",
            c"scriptScreen",
            c"scriptHistory",
            c"scriptLastOutput",
            c"scriptLastExitStatus",
            c"scriptTab",
        ] {
            methods.push((key, getter, keyed));
        }
        // Commands sent to a terminal (split, focus) are done as any other.
        methods.push((
            c"handleMighttyScriptCommand:",
            receive as *const c_void,
            c"@@:@",
        ));
        register_class(TERMINAL, c"NSObject", &methods);

        register_class(
            c"MighttyScriptCommand",
            c"NSScriptCommand",
            &[(
                c"performDefaultImplementation",
                perform as *const c_void,
                keyed,
            )],
        );

        // The app's terminals, through its delegate.
        let cls = object_getClass(delegate);
        for (name, imp, types) in [
            (
                c"application:delegateHandlesKey:",
                handles_key as *const c_void,
                c"c@:@@",
            ),
            (c"scriptTerminals", app_get as *const c_void, keyed),
            (c"scriptFocusedTerminal", app_get as *const c_void, keyed),
            (
                c"valueInScriptTerminalsWithUniqueID:",
                terminal_with_id as *const c_void,
                c"@@:@",
            ),
        ] {
            class_addMethod(cls, sel(name), imp, types.as_ptr());
        }

        // Every window's tabs; none for windows that aren't a terminal's.
        let window = class(c"NSWindow");
        for (name, imp, types) in [
            (c"scriptTabs", window_get as *const c_void, keyed),
            (c"scriptSelectedTab", window_get as *const c_void, keyed),
            (
                c"setScriptSelectedTab:",
                window_select as *const c_void,
                setting,
            ),
            (
                c"valueInScriptTabsWithUniqueID:",
                tab_with_id as *const c_void,
                c"@@:@",
            ),
        ] {
            class_addMethod(window, sel(name), imp, types.as_ptr());
        }
        // `close` closes a terminal's window without asking, as for tabs
        // and terminals: undo brings it back. Other windows close as AppKit does.
        let old = class_replaceMethod(
            window,
            sel(c"handleCloseScriptCommand:"),
            close_window as *const c_void,
            c"@@:@".as_ptr(),
        );
        WINDOW_CLOSE.store(old as usize, Ordering::Relaxed);
    }
}

/// AppKit's own `-[NSWindow handleCloseScriptCommand:]`.
static WINDOW_CLOSE: AtomicUsize = AtomicUsize::new(0);

// ---- Objects ----

/// A new tab or terminal object (`cls`) for `id`, autoreleased.
fn object(cls: &CStr, id: u64) -> Id {
    // SAFETY: the class was made with no ivars of its own; the extra bytes
    // hold the id, written before anyone else sees the object.
    unsafe {
        let obj = class_createInstance(class(cls), size_of::<u64>());
        object_getIndexedIvars(obj).cast::<u64>().write(id);
        msg!(msg!(obj, c"init"), c"autorelease")
    }
}

/// The id a tab or terminal object was made with.
///
/// # Safety
/// `obj` must be one made by `object`.
unsafe fn id_of(obj: Id) -> u64 {
    // SAFETY: as the caller promises, it has the id in its extra bytes.
    unsafe { object_getIndexedIvars(obj).cast::<u64>().read() }
}

/// Whether `obj` is an object of class `cls`, or of a subclass.
fn is(obj: Id, cls: &CStr) -> bool {
    if obj.is_null() {
        return false;
    }
    // SAFETY: any object answers isKindOfClass:.
    let kind: Bool = unsafe { msg!(obj, c"isKindOfClass:", class(cls)) };
    kind != NO
}

fn terminal(id: PaneId) -> Id {
    object(TERMINAL, id)
}

fn tab(id: u64) -> Id {
    object(TAB, id)
}

fn number(n: i64) -> Id {
    // SAFETY: documented class method; autoreleased.
    unsafe { msg!(class(c"NSNumber"), c"numberWithLongLong:", n) }
}

fn boolean(b: bool) -> Id {
    // SAFETY: documented class method; autoreleased.
    unsafe {
        msg!(
            class(c"NSNumber"),
            c"numberWithBool:",
            if b { YES } else { NO }
        )
    }
}

fn array(items: impl IntoIterator<Item = Id>) -> Id {
    // SAFETY: documented methods; the array is autoreleased.
    unsafe {
        let out: Id = msg!(class(c"NSMutableArray"), c"array");
        for item in items {
            call!(out, c"addObject:", item);
        }
        out
    }
}

/// A selector's name, as a key.
fn key_of(cmd: Sel) -> String {
    // SAFETY: selectors' names are static C strings.
    unsafe { CStr::from_ptr(sel_getName(cmd)) }
        .to_string_lossy()
        .into_owned()
}

/// `value` as text, if it's an NSString.
fn text(value: Id) -> Option<String> {
    // SAFETY: checked to be an NSString first.
    is(value, c"NSString").then(|| unsafe { string_from_ns(value) })
}

/// `value` as a whole number, if it's an NSNumber.
fn integer(value: Id) -> Option<i64> {
    // SAFETY: checked to be an NSNumber first.
    is(value, c"NSNumber").then(|| unsafe { msg!(value, c"longLongValue") })
}

/// Reports an error to the script running the current command.
fn report(number: isize, message: &str) {
    // SAFETY: documented methods; there's no current command outside one.
    unsafe {
        let command: Id = msg!(class(c"NSScriptCommand"), c"currentCommand");
        if !command.is_null() {
            fail(command, number, message);
        }
    }
}

/// Sets `command`'s error.
///
/// # Safety
/// `command` must be an NSScriptCommand.
unsafe fn fail(command: Id, number: isize, message: &str) -> Id {
    // SAFETY: as the caller promises.
    unsafe {
        call!(command, c"setScriptErrorNumber:", number as i32);
        call!(command, c"setScriptErrorString:", nsstring(message));
    }
    NIL
}

extern "C" fn specifier(this: Id, _: Sel) -> Id {
    // SAFETY: `this` is one of ours; documented methods, autoreleased results.
    unsafe {
        let id = id_of(this);
        let (container_class, container, key) = if is(this, TERMINAL) {
            (class(c"NSApplication"), NIL, "scriptTerminals")
        } else {
            let Some(t) = app::script_tab(id) else {
                return NIL;
            };
            let window: Id = msg!(t.window, c"objectSpecifier");
            (class(c"NSWindow"), window, "scriptTabs")
        };
        let description: Id = msg!(
            class(c"NSScriptClassDescription"),
            c"classDescriptionForClass:",
            container_class
        );
        let spec: Id = msg!(class(c"NSUniqueIDSpecifier"), c"alloc");
        let spec: Id = msg!(
            spec,
            c"initWithContainerClassDescription:containerSpecifier:key:uniqueID:",
            description,
            container,
            nsstring(key),
            number(id as i64)
        );
        msg!(spec, c"autorelease")
    }
}

extern "C" fn equal(this: Id, _: Sel, other: Id) -> Bool {
    // SAFETY: the same class means it's one of ours too.
    let same = !other.is_null()
        && unsafe {
            object_getClass(other) == object_getClass(this) && id_of(other) == id_of(this)
        };
    if same { YES } else { NO }
}

extern "C" fn hash(this: Id, _: Sel) -> u64 {
    // SAFETY: `this` is one of ours.
    unsafe { id_of(this) }
}

/// Every property of tabs and terminals: what's asked is the selector's name.
extern "C" fn get(this: Id, cmd: Sel) -> Id {
    // SAFETY: `this` is one of ours.
    let id = unsafe { id_of(this) };
    let key = key_of(cmd);
    let value = if is(this, TERMINAL) {
        terminal_property(id, &key)
    } else {
        tab_property(id, &key)
    };
    value.unwrap_or(NIL)
}

fn tab_property(id: u64, key: &str) -> Option<Id> {
    if key == "uniqueID" {
        return Some(number(id as i64));
    }
    let t = app::script_tab(id)?;
    Some(match key {
        "scriptIndex" => number(t.index as i64 + 1),
        "scriptTitle" => nsstring(&t.title),
        "scriptColor" => nsstring(&t.color?),
        "scriptSelected" => boolean(t.selected),
        "scriptFocusedTerminal" => terminal(t.focused?),
        "scriptWindow" => t.window,
        "scriptTerminals" => array(t.panes.into_iter().map(terminal)),
        _ => return None,
    })
}

fn terminal_property(id: PaneId, key: &str) -> Option<Id> {
    match key {
        "uniqueID" => return Some(number(id as i64)),
        "scriptTitle" => return Some(nsstring(&app::script_title(id)?)),
        "scriptTab" => return Some(tab(app::script_tab_of(id)?)),
        _ => {}
    }
    let pane = app::script_mux()?.pane(id)?;
    let status = pane.status();
    let term = pane.term.lock().unwrap();
    Some(match key {
        "scriptDirectory" => nsstring(term.cwd()?),
        "scriptCommand" => nsstring(&pane.command),
        "scriptBusy" => boolean(matches!(
            status,
            Status::Running | Status::Working | Status::Waiting
        )),
        "scriptExited" => boolean(pane.exit_status().is_some()),
        "scriptScreen" => nsstring(term.screen_text().trim_end()),
        "scriptHistory" => {
            let last = term.lines_scrolled() + term.rows() as u64;
            let all = term.text_range((term.first_line(), 0), (last, usize::MAX));
            nsstring(all.trim_end())
        }
        "scriptLastOutput" => {
            let block = term.command_blocks().pop()?;
            nsstring(term.block_output(&block).trim_end())
        }
        "scriptLastExitStatus" => {
            let block = term
                .command_blocks()
                .into_iter()
                .rev()
                .find(|b| b.end_line.is_some())?;
            number(block.exit_code?.into())
        }
        _ => return None,
    })
}

extern "C" fn set(this: Id, cmd: Sel, value: Id) {
    // SAFETY: `this` is one of ours.
    let id = unsafe { id_of(this) };
    let key = key_of(cmd);
    if is(this, TERMINAL) {
        if key == "setScriptTitle:" {
            app::script_set_title(id, &text(value).unwrap_or_default());
        }
        return;
    }
    let change = match key.as_str() {
        "setScriptTitle:" => TabChange::Title(text(value).unwrap_or_default()),
        // missing value, or "", takes it off.
        "setScriptColor:" => TabChange::Color(text(value).filter(|c| !c.trim().is_empty())),
        "setScriptSelected:" if integer(value) == Some(0) => return,
        "setScriptSelected:" => TabChange::Select,
        _ => return,
    };
    if let Err(e) = app::script_change_tab(id, change) {
        report(FAILED, &e);
    }
}

/// `close tab …` and `close terminal …`: without asking; undo brings it back.
extern "C" fn close(this: Id, _: Sel, _command: Id) -> Id {
    // SAFETY: `this` is one of ours.
    let id = unsafe { id_of(this) };
    if is(this, TERMINAL) {
        app::script_close_pane(id);
    } else {
        app::script_close_tab(id);
    }
    NIL
}

extern "C" fn terminal_with_id(_: Id, _: Sel, id: Id) -> Id {
    let id = integer(id).unwrap_or(-1);
    let found = app::script_terminals().contains(&(id as u64));
    if found { terminal(id as u64) } else { NIL }
}

extern "C" fn tab_with_id(window: Id, _: Sel, id: Id) -> Id {
    let id = integer(id).unwrap_or(-1) as u64;
    if app::script_mux().is_some() && app::script_tabs(window).contains(&id) {
        tab(id)
    } else {
        NIL
    }
}

// ---- The app and its windows ----

extern "C" fn handles_key(_: Id, _: Sel, _app: Id, key: Id) -> Bool {
    let ours = matches!(
        text(key).as_deref(),
        Some("scriptTerminals" | "scriptFocusedTerminal")
    );
    if ours && app::script_mux().is_some() {
        YES
    } else {
        NO
    }
}

extern "C" fn app_get(_: Id, cmd: Sel) -> Id {
    match key_of(cmd).as_str() {
        "scriptTerminals" => array(app::script_terminals().into_iter().map(terminal)),
        _ => app::script_focused().map_or(NIL, terminal),
    }
}

extern "C" fn window_get(window: Id, cmd: Sel) -> Id {
    let tabs = if app::script_mux().is_some() {
        app::script_tabs(window)
    } else {
        Vec::new()
    };
    match key_of(cmd).as_str() {
        "scriptTabs" => array(tabs.into_iter().map(tab)),
        _ => tabs
            .into_iter()
            .find(|&t| app::script_tab(t).is_some_and(|t| t.selected))
            .map_or(NIL, tab),
    }
}

extern "C" fn window_select(window: Id, _: Sel, value: Id) {
    if !is(value, TAB) {
        return report(FAILED, "Expected a tab");
    }
    // SAFETY: checked to be a tab object.
    let id = unsafe { id_of(value) };
    if !app::script_tabs(window).contains(&id) {
        return report(FAILED, "That tab is in another window");
    }
    if let Err(e) = app::script_change_tab(id, TabChange::Select) {
        report(FAILED, &e);
    }
}

extern "C" fn close_window(window: Id, cmd: Sel, command: Id) -> Id {
    if app::script_mux().is_some() && !app::script_tabs(window).is_empty() {
        // SAFETY: main thread; a live NSWindow.
        unsafe { call!(window, c"close") };
        return NIL;
    }
    let old = WINDOW_CLOSE.load(Ordering::Relaxed);
    if old == 0 {
        return NIL;
    }
    // SAFETY: AppKit's method this one replaced, with its signature.
    let old: extern "C" fn(Id, Sel, Id) -> Id = unsafe { std::mem::transmute(old) };
    old(window, cmd, command)
}

// ---- Commands ----

/// A command a terminal was sent: `command` names it as its receiver.
extern "C" fn receive(_: Id, _: Sel, command: Id) -> Id {
    perform(command, NIL)
}

extern "C" fn perform(command: Id, _: Sel) -> Id {
    // SAFETY: `command` is a MighttyScriptCommand; documented methods.
    unsafe {
        let name = string_from_ns(msg!(msg!(command, c"commandDescription"), c"commandName"));
        let Some(mux) = app::script_mux() else {
            return fail(
                command,
                FAILED,
                "AppleScript is turned off in Mightty's settings (macos-applescript)",
            );
        };
        match run(command, &name, mux) {
            Ok(result) => result,
            Err((number, message)) => fail(command, number, &message),
        }
    }
}

type Failure = (isize, String);

/// Does `command`, named `name`. Waiting ones suspend it and answer later.
///
/// # Safety
/// `command` must be a MighttyScriptCommand.
unsafe fn run(command: Id, name: &str, mux: Arc<Mux>) -> Result<Id, Failure> {
    // SAFETY: as the caller promises.
    let arg = |key: &str| unsafe {
        let args: Id = msg!(command, c"evaluatedArguments");
        if args.is_null() {
            NIL
        } else {
            msg!(args, c"objectForKey:", nsstring(key))
        }
    };
    // The direct parameter: an object it was sent to, or a value.
    // SAFETY: as the caller promises.
    let direct = || unsafe {
        let receivers: Id = msg!(command, c"evaluatedReceivers");
        if receivers.is_null() {
            msg!(command, c"directParameter")
        } else {
            receivers
        }
    };
    let seconds = |default: u64| {
        let s = integer(arg("seconds")).map_or(default, |s| s.max(0) as u64);
        Value::from(s.saturating_mul(1000))
    };
    match name {
        "new window" => {
            let (cols, rows) = app::script_window_size();
            spawn(&mux, "window", None, &arg, Some((cols, rows)))
        }
        "new tab" => {
            let window = arg("window");
            let beside = if window.is_null() {
                app::script_focused()
            } else {
                // SAFETY: an NSWindow from the script, maybe not a terminal's.
                let selected: Id = unsafe { msg!(window, c"scriptSelectedTab") };
                if selected.is_null() {
                    return Err((FAILED, "That window has no tabs".into()));
                }
                // SAFETY: a tab object.
                app::script_tab(unsafe { id_of(selected) }).and_then(|t| t.focused)
            };
            spawn(&mux, "tab", beside, &arg, None)
        }
        "split" => {
            let at = terminal_in(direct())?;
            let down = integer(arg("direction")) == Some(DOWN.into());
            spawn(
                &mux,
                if down { "down" } else { "right" },
                Some(at),
                &arg,
                None,
            )
        }
        "input" => {
            let text = text(direct()).ok_or((MISSING, "Expected the text to type".into()))?;
            let pane = terminal_in(arg("terminal"))?;
            let enter = integer(arg("enter")).is_some_and(|e| e != 0);
            let params = Value::object([
                ("pane", pane.into()),
                ("text", text.into()),
                ("enter", enter.into()),
            ]);
            // Enter waits for the echo: off the main thread.
            if enter {
                return Ok(later(command, mux, "pane.send_text", params, |_| NIL));
            }
            call(&mux, "pane.send_text", &params).map(|_| NIL)
        }
        "send key" => {
            let value = direct();
            let keys: Vec<Value> = match text(value) {
                Some(key) => vec![key_name(&key).into()],
                None => list(value)
                    .into_iter()
                    .map(|k| text(k).map(|k| key_name(&k).into()))
                    .collect::<Option<_>>()
                    .ok_or((FAILED, "Expected a key's name, or a list of them".into()))?,
            };
            let pane = terminal_in(arg("terminal"))?;
            let params = Value::object([("pane", pane.into()), ("keys", Value::Array(keys))]);
            call(&mux, "pane.send_keys", &params).map(|_| NIL)
        }
        "run command" => {
            let line = text(direct()).ok_or((MISSING, "Expected the command to run".into()))?;
            let mut params =
                Value::object([("command", line.into()), ("timeout_ms", seconds(RUN_WAIT))]);
            let at = arg("terminal");
            if !at.is_null() {
                params.insert("pane", terminal_in(at)?);
            }
            Ok(later(command, mux, "pane.run", params, command_result))
        }
        "wait for text" => {
            let text = text(direct()).ok_or((MISSING, "Expected the text to wait for".into()))?;
            let params = Value::object([
                ("pane", terminal_in(arg("terminal"))?.into()),
                ("text", text.into()),
                ("timeout_ms", seconds(WAIT)),
            ]);
            Ok(later(command, mux, "pane.wait", params, |r| {
                boolean(r["matched"].as_str() == Some("text"))
            }))
        }
        "wait for command" => {
            let pane = terminal_in(arg("terminal"))?;
            // Nothing running: nothing to wait for.
            let running = mux.pane(pane).is_some_and(|p| {
                matches!(
                    p.status(),
                    Status::Running | Status::Working | Status::Waiting
                )
            });
            if !running {
                return Ok(boolean(true));
            }
            let params = Value::object([
                ("pane", pane.into()),
                ("command_finished", true.into()),
                ("timeout_ms", seconds(WAIT)),
            ]);
            Ok(later(command, mux, "pane.wait", params, |r| {
                boolean(r["matched"].as_str() == Some("command_finished"))
            }))
        }
        "focus" => {
            let pane = terminal_in(direct())?;
            if !app::script_focus(pane) {
                return Err((NO_SUCH_OBJECT, format!("Terminal {pane} isn't in a window")));
            }
            Ok(NIL)
        }
        _ => Err((FAILED, format!("Mightty doesn't know “{name}”"))),
    }
}

/// The terminal `value` is (or the one in a list of one).
fn terminal_in(value: Id) -> Result<PaneId, Failure> {
    let value = match list(value).as_slice() {
        [one] => *one,
        _ => value,
    };
    if !is(value, TERMINAL) {
        return Err((MISSING, "Expected a terminal".into()));
    }
    // SAFETY: checked to be a terminal object.
    Ok(unsafe { id_of(value) })
}

/// The items of `value` if it's an NSArray, else none.
fn list(value: Id) -> Vec<Id> {
    // SAFETY: checked to be an NSArray first.
    unsafe {
        if !is(value, c"NSArray") {
            return Vec::new();
        }
        let count: usize = msg!(value, c"count");
        (0..count)
            .map(|i| msg!(value, c"objectAtIndex:", i))
            .collect()
    }
}

/// A key's name as the control socket takes it: `ctrl+c` as `ctrl-c`.
fn key_name(name: &str) -> String {
    let name = name.trim().to_lowercase();
    if name.len() > 1 {
        name.replace('+', "-")
    } else {
        name
    }
}

/// Starts a terminal at `placement` (beside `beside`), with the `command`
/// and `directory` arguments, and gives it the keys.
fn spawn(
    mux: &Arc<Mux>,
    placement: &str,
    beside: Option<PaneId>,
    arg: &dyn Fn(&str) -> Id,
    size: Option<(u16, u16)>,
) -> Result<Id, Failure> {
    let mut params = Value::object([("placement", placement.into())]);
    if let Some(beside) = beside {
        params.insert("beside", beside);
    }
    if let Some(command) = text(arg("command")).filter(|c| !c.trim().is_empty()) {
        params.insert("command", command);
    }
    // A split starts where the split terminal is, unless told otherwise.
    let directory = text(arg("directory")).or_else(|| {
        let pane = mux.pane(beside?)?;
        (placement != "tab").then(|| pane.term.lock().unwrap().cwd().map(str::to_owned))?
    });
    if let Some(directory) = directory {
        params.insert("cwd", expand_home(&directory));
    }
    if let Some((cols, rows)) = size {
        params.insert("cols", cols);
        params.insert("rows", rows);
    }
    let info = call(mux, "pane.spawn", &params)?;
    let id = info["id"]
        .as_u64()
        .ok_or((FAILED, "The terminal didn't start".into()))?;
    app::script_focus(id);
    Ok(terminal(id))
}

/// `~` and `~/…` as the home folder.
fn expand_home(path: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{home}{rest}"),
        _ => path.to_owned(),
    }
}

/// A control socket method, its error as a script's.
fn call(mux: &Arc<Mux>, method: &str, params: &Value) -> Result<Value, Failure> {
    mightty_mux::handle(mux, method, params).map_err(failure)
}

fn failure(e: RpcError) -> Failure {
    let mut message = e.message;
    // Sentence case, as AppleScript's own errors.
    if let Some(first) = message.get(..1) {
        message = first.to_uppercase() + &message[1..];
    }
    let number = if message.starts_with("No pane") {
        NO_SUCH_OBJECT
    } else {
        FAILED
    };
    (number, message)
}

/// `run command`'s record: output and exit status.
fn command_result(result: &Value) -> Id {
    let output = result["output"].as_str().unwrap_or_default();
    let status = match result["exit_code"].as_i64() {
        Some(code) if result["timed_out"].as_bool() != Some(true) => number(code),
        // SAFETY: documented class method.
        _ => unsafe { msg!(class(c"NSNull"), c"null") },
    };
    // SAFETY: documented methods; autoreleased.
    unsafe {
        let record: Id = msg!(class(c"NSMutableDictionary"), c"dictionary");
        call!(
            record,
            c"setObject:forKey:",
            nsstring(output.trim_end()),
            nsstring("output")
        );
        call!(record, c"setObject:forKey:", status, nsstring("exitStatus"));
        record
    }
}

/// What a suspended command is waiting on, handed back to the main thread.
struct Pending {
    command: usize,
    result: Result<Value, RpcError>,
    answer: fn(&Value) -> Id,
}

/// Runs a control socket method that waits, off the main thread so the
/// app goes on; `command`, the one being performed, answers with `answer`
/// of its result then.
fn later(
    command: Id,
    mux: Arc<Mux>,
    method: &'static str,
    params: Value,
    answer: fn(&Value) -> Id,
) -> Id {
    // SAFETY: documented methods; kept until `resume` releases it.
    unsafe {
        call!(command, c"retain");
        call!(command, c"suspendExecution");
    }
    let command = command as usize;
    std::thread::spawn(move || {
        // A panic still answers, rather than leave the script waiting.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            mightty_mux::handle(&mux, method, &params)
        }))
        .unwrap_or_else(|_| {
            Err(RpcError {
                code: -32603,
                message: format!("{method} failed"),
            })
        });
        let pending = Box::new(Pending {
            command,
            result,
            answer,
        });
        run_on_main_with(Box::into_raw(pending) as usize, resume);
    });
    NIL
}

extern "C" fn resume(context: *mut c_void) {
    // SAFETY: the box `later` made, handed over once.
    let pending = unsafe { Box::from_raw(context.cast::<Pending>()) };
    let command = pending.command as Id;
    // SAFETY: main thread; the command was retained by `later`.
    unsafe {
        let pool = crate::ffi::objc_autoreleasePoolPush();
        let value = match &pending.result {
            Ok(result) => (pending.answer)(result),
            Err(e) => {
                let (number, message) = failure(RpcError {
                    code: e.code,
                    message: e.message.clone(),
                });
                fail(command, number, &message)
            }
        };
        call!(command, c"resumeExecutionWithResult:", value);
        call!(command, c"release");
        crate::ffi::objc_autoreleasePoolPop(pool);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_and_paths() {
        assert_eq!(key_name("Ctrl+C"), "ctrl-c");
        assert_eq!(key_name("enter"), "enter");
        assert_eq!(key_name("+"), "+");
        let home = std::env::var("HOME").unwrap_or_default();
        assert_eq!(expand_home("~/code"), format!("{home}/code"));
        assert_eq!(expand_home("~"), home);
        assert_eq!(expand_home("~other/x"), "~other/x");
        assert_eq!(expand_home("/tmp"), "/tmp");
    }

    /// Each key and command the dictionary names is answered here.
    #[test]
    fn dictionary_matches_the_code() {
        let sdef = include_str!("../../../assets/Mightty.sdef");
        let code = include_str!("scripting.rs");
        let quoted = |marker: &str| -> Vec<String> {
            sdef.split(marker)
                .skip(1)
                .filter_map(|rest| rest.split('"').next())
                .map(str::to_owned)
                .collect()
        };
        for key in quoted("<cocoa key=\"")
            .iter()
            .filter(|k| k.starts_with("script"))
        {
            assert!(code.contains(&format!("c\"{key}\"")), "no method for {key}");
        }
        for name in quoted("<command name=\"") {
            assert!(
                code.contains(&format!("\"{name}\" =>")),
                "{name} isn't handled"
            );
        }
    }

    #[test]
    fn errors_read_as_sentences() {
        let e = failure(RpcError {
            code: -32602,
            message: "no pane 7".into(),
        });
        assert_eq!(e, (NO_SUCH_OBJECT, "No pane 7".into()));
    }
}

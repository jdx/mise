use std::ffi::{CStr, c_int};

use mlua::{Error, Lua, Result, Value, ffi};

use super::pcall::mod_pcall;

const DELIBERATE_ERROR: &str = "mise_deliberate_error";
const DELIBERATE_ERROR_KEY: &CStr = c"mise_deliberate_error";
const NATIVE_XPCALL: &str = "mise_native_xpcall";
const NATIVE_XPCALL_KEY: &CStr = c"mise_native_xpcall";
const TRACEBACK: &str = "\nstack traceback:";

/// Replaces the global `error` with one that remembers the last value raised
/// with level 0, for [`deliberate_message`].
///
/// mlua appends a stack trace to every error, and afterwards nothing tells
/// `error(message, 0)` from a failure inside a C function, which has no
/// position either. It has to be a C function: a Lua wrapper would lose the
/// position in `return error(message)`, whose tail call drops the caller's frame.
///
/// Also replaces every function that can catch an error, so that a caught one is
/// forgotten and a later failure with the same text keeps its trace. That
/// includes the `pcall` of [`mod_pcall`], which this installs.
///
/// Does nothing the second time. A plugin that failed to load is set up again on
/// the next try, and wrapping the replacements would nest them, or make `xpcall`
/// call itself without end.
pub(crate) fn mod_error(lua: &Lua) -> Result<()> {
    if !lua.named_registry_value::<Value>(NATIVE_XPCALL)?.is_nil() {
        return Ok(());
    }
    mod_pcall(lua)?;
    // SAFETY: `raise` follows the calling convention of a Lua C function.
    let error = unsafe { lua.create_c_function(raise)? };
    lua.globals().set("error", error)?;
    // `pcall` and `coroutine.resume` run the function on its own stack, so a Lua
    // wrapper does not change the levels it sees. `xpcall` uses the caller's.
    let native: Value = lua.globals().get("xpcall")?;
    lua.set_named_registry_value(NATIVE_XPCALL, native)?;
    // SAFETY: `xpcall` follows the calling convention of a Lua C function.
    let xpcall = unsafe { lua.create_c_function(xpcall)? };
    lua.globals().set("xpcall", xpcall)?;
    let forget = lua.create_function(|lua, ()| lua.unset_named_registry_value(DELIBERATE_ERROR))?;
    lua.load(
        r#"
        local forget = ...
        local function settle(ok, ...)
            if not ok then forget() end
            return ok, ...
        end
        local function forgetting(catch)
            return function(...)
                return settle(catch(...))
            end
        end
        pcall = forgetting(pcall)
        coroutine.resume = forgetting(coroutine.resume)
        "#,
    )
    .set_name("=pcall")
    .call(forget)
}

/// Lua 5.1's `luaB_error`, plus the note about level 0.
///
/// `lua_error` unwinds past this frame, so nothing here may need dropping.
unsafe extern "C-unwind" fn raise(state: *mut ffi::lua_State) -> c_int {
    // SAFETY: Lua calls this with a valid state and at least `LUA_MINSTACK` free
    // slots. `lua_settop` makes sure index 1 exists.
    unsafe {
        let level = ffi::luaL_optinteger(state, 2, 1);
        ffi::lua_settop(state, 1);
        if level == 0 {
            ffi::lua_pushvalue(state, 1);
            ffi::lua_setfield(state, ffi::LUA_REGISTRYINDEX, DELIBERATE_ERROR_KEY.as_ptr());
        } else if level > 0 && ffi::lua_isstring(state, 1) != 0 {
            ffi::luaL_where(state, c_int::try_from(level).unwrap_or(c_int::MAX));
            ffi::lua_pushvalue(state, 1);
            ffi::lua_concat(state, 2);
        }
        ffi::lua_error(state)
    }
}

/// The native `xpcall`, which also forgets the error it caught. It runs the native
/// function in its own frame, because another one would shift the position that
/// `error(message, level)` reports.
unsafe extern "C-unwind" fn xpcall(state: *mut ffi::lua_State) -> c_int {
    // SAFETY: Lua calls this with a valid state and at least `LUA_MINSTACK` free
    // slots. The native function finds its own arguments on the stack, needs no
    // upvalues, and leaves its results on top, the first of them a boolean.
    unsafe {
        ffi::lua_getfield(state, ffi::LUA_REGISTRYINDEX, NATIVE_XPCALL_KEY.as_ptr());
        let native = ffi::lua_tocfunction(state, -1);
        ffi::lua_settop(state, -2);
        let Some(native) = native else {
            return ffi::luaL_error(state, c"xpcall is not available".as_ptr());
        };
        let results = native(state);
        if ffi::lua_toboolean(state, -results) == 0 {
            ffi::lua_pushnil(state);
            ffi::lua_setfield(state, ffi::LUA_REGISTRYINDEX, DELIBERATE_ERROR_KEY.as_ptr());
        }
        results
    }
}

/// The message of `err` without its stack trace, if a plugin raised it with
/// `error(message, 0)`. `None` for every other error. Forgets the recorded value,
/// so it cannot match an error of the plugin's next hook.
pub(crate) fn deliberate_message(lua: &Lua, err: &Error) -> Option<String> {
    let raised: Value = lua.named_registry_value(DELIBERATE_ERROR).ok()?;
    lua.unset_named_registry_value(DELIBERATE_ERROR).ok()?;
    if raised.is_nil() {
        return None;
    }
    // Rust code may have handled the recorded error, so it has to be this one.
    let raised = raised.to_string().ok()?;
    // An error passing through a Rust callback, such as the loader of an embedded
    // library, is wrapped in a `CallbackError`.
    let mut causes = std::iter::successors(Some(err), |err| err.parent());
    let is_raised = causes.any(|err| match err {
        Error::RuntimeError(text) => text
            .strip_prefix(&raised)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(TRACEBACK)),
        err => err.to_string() == raised,
    });
    if !is_raised {
        return None;
    }
    // A caught error of a module function, such as `cmd.exec`, brings its own trace.
    // Its header is alone on its line and a frame follows, unlike a message with the same words.
    let message = raised
        .split(&format!("{TRACEBACK}\n\t"))
        .next()
        .unwrap_or_default();
    Some(message.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn message(code: &str) -> (Option<String>, String) {
        let lua = Lua::new();
        mod_error(&lua).unwrap();
        let fail = lua
            .create_function(|_, ()| Err::<(), _>(Error::RuntimeError("no device".into())))
            .unwrap();
        lua.globals().set("fail", fail).unwrap();
        let err = lua
            .load(code)
            .set_name("=hook")
            .exec_async()
            .await
            .unwrap_err();
        (deliberate_message(&lua, &err), err.to_string())
    }

    #[tokio::test]
    async fn level_zero_is_only_the_message() {
        let (msg, full) = message("error('no answer\\nis it on?', 0)").await;
        assert_eq!(msg.as_deref(), Some("no answer\nis it on?"));
        assert!(full.contains("stack traceback:"), "{full}");
    }

    #[tokio::test]
    async fn a_message_may_mention_a_traceback() {
        let (msg, _) = message("error('bad reply\\nstack traceback: missing', 0)").await;
        assert_eq!(msg.as_deref(), Some("bad reply\nstack traceback: missing"));
    }

    #[test]
    fn level_zero_inside_a_rust_callback_is_only_the_message() {
        let lua = Lua::new();
        mod_error(&lua).unwrap();
        let loader = lua
            .create_function(|lua, ()| lua.load("error('log in first', 0)").exec())
            .unwrap();
        let err = lua
            .load("local loader = ...; loader()")
            .call::<()>(loader)
            .unwrap_err();
        assert!(matches!(err, Error::CallbackError { .. }), "{err:?}");
        assert_eq!(
            deliberate_message(&lua, &err).as_deref(),
            Some("log in first")
        );
    }

    #[tokio::test]
    async fn rethrown_errors_are_only_the_message() {
        for code in [
            "local _, err = pcall(fail); error(err, 0)",
            "local _, err = pcall(fail); error(tostring(err), 0)",
        ] {
            let (msg, _) = message(code).await;
            assert_eq!(msg.as_deref(), Some("runtime error: no device"), "{code}");
        }
        let (msg, _) = message("local _, err = pcall(error, 'x', 0); error(err, 0)").await;
        assert_eq!(msg.as_deref(), Some("x"));
    }

    #[tokio::test]
    async fn other_errors_keep_their_trace() {
        for (code, text) in [
            ("error('boom')", "hook:1: boom"),
            ("return error('boom')", "hook:1: boom"),
            (
                "local function f() error('boom', 2) end\nf()",
                "hook:2: boom",
            ),
            ("local t; t.x = 1", "attempt to index"),
            ("table.sort({1, 'a'})", "attempt to compare"),
            ("fail()", "no device"),
            ("error()", "nil"),
            ("error(nil, 0)", "nil"),
            ("pcall(error, 'caught', 0); fail()", "no device"),
            (
                "local function f() error('boom') end\nlocal _, err = pcall(f); pcall(error, err, 0); f()",
                "hook:1: boom",
            ),
            ("pcall(error, 'same', 0); assert(false, 'same')", "same"),
            (
                "xpcall(function() error('same', 0) end, tostring); assert(false, 'same')",
                "same",
            ),
            (
                "coroutine.resume(coroutine.create(function() error('same', 0) end))\nassert(false, 'same')",
                "same",
            ),
        ] {
            let (msg, full) = message(code).await;
            assert_eq!(msg, None, "{code}");
            assert!(full.contains(text), "{code}: {full}");
            assert!(full.contains("stack traceback:"), "{code}: {full}");
        }
    }

    #[test]
    fn xpcall_behaves_like_the_native_one() {
        let code = r#"
            local function fail() error("boom", 3) end
            local function invoke()
                local ok, err = xpcall(fail, function(e) return e end)
                return tostring(ok) .. " " .. err
            end
            local function tail() return xpcall(fail, function(e) return e end) end
            local _, tail_err = tail()
            local a, b, c = xpcall(function() return 1, nil, 3 end, tostring)
            local d, e = pcall(xpcall)
            return table.concat({
                invoke(), tail_err, tostring(a), b, tostring(c), tostring(d), tostring(e),
            }, "|")
        "#;
        let run = |lua: &Lua| -> String { lua.load(code).set_name("=hook").eval().unwrap() };
        let lua = Lua::new();
        mod_pcall(&lua).unwrap();
        let native = run(&lua);
        assert!(
            native.starts_with("false hook:4: boom|hook:7: boom|true|1|"),
            "{native}"
        );
        let lua = Lua::new();
        mod_error(&lua).unwrap();
        assert_eq!(run(&lua), native);
    }

    #[test]
    fn can_be_set_up_again() {
        let lua = Lua::new();
        let functions = || -> Vec<mlua::Function> {
            let get = "return { error, pcall, xpcall, coroutine.resume }";
            lua.load(get).eval().unwrap()
        };
        mod_error(&lua).unwrap();
        let first = functions();
        mod_error(&lua).unwrap();
        assert_eq!(functions(), first);
        let out: String = lua
            .load(
                r#"
                local function fail() error("boom", 0) end
                local _, a = xpcall(fail, function(e) return e end)
                local _, b = pcall(fail)
                local _, c = coroutine.resume(coroutine.create(fail))
                return a .. b .. c
                "#,
            )
            .eval()
            .unwrap();
        assert_eq!(out, "boomboomboom");
        let err = lua.load("error('same', 0)").exec().unwrap_err();
        assert_eq!(deliberate_message(&lua, &err).as_deref(), Some("same"));
    }

    #[test]
    fn a_reported_error_is_forgotten() {
        let lua = Lua::new();
        mod_error(&lua).unwrap();
        let err = lua.load("error('same', 0)").exec().unwrap_err();
        assert_eq!(deliberate_message(&lua, &err).as_deref(), Some("same"));
        let err = lua.load("assert(false, 'same')").exec().unwrap_err();
        assert_eq!(deliberate_message(&lua, &err), None);
    }

    #[test]
    fn raises_values_like_the_native_error() {
        let lua = Lua::new();
        mod_error(&lua).unwrap();
        let (code, msg): (i64, String) = lua
            .load(
                r#"
                local _, a = pcall(error, { code = 7 })
                local _, b = pcall(error, { code = 1 }, 0)
                local _, c = pcall(error, "plain", 0)
                return a.code + b.code, c
                "#,
            )
            .eval()
            .unwrap();
        assert_eq!((code, msg.as_str()), (8, "plain"));
    }
}

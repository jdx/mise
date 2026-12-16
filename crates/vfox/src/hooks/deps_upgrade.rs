//! Local project upgrades exchange the same JSON-shaped tables as the
//! script protocol. The host validates the plan and chooses what to apply.
use mlua::{FromLua, IntoLua, Lua, LuaSerdeExt, Value};
use serde_json::Value as Json;

use crate::{Plugin, error::Result};

struct Request(Json);

impl IntoLua for Request {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        lua.to_value(&self.0)
    }
}

struct Plan(Vec<Json>);

impl FromLua for Plan {
    fn from_lua(value: Value, lua: &Lua) -> mlua::Result<Self> {
        let table = value
            .as_table()
            .ok_or_else(|| mlua::Error::external("DepsUpgradePlan must return an array"))?;
        let len = table.raw_len();
        let mut changes = Vec::with_capacity(len);
        for i in 1..=len {
            changes.push(lua.from_value(table.raw_get(i)?)?);
        }
        if table
            .clone()
            .pairs::<usize, Value>()
            .collect::<mlua::Result<Vec<_>>>()?
            .len()
            != len
        {
            return Err(mlua::Error::external(
                "DepsUpgradePlan must return an array",
            ));
        }
        Ok(Self(changes))
    }
}

impl Plugin {
    /// Return proposed changes for mise to filter before invoking apply.
    pub async fn deps_upgrade_plan(&self, request: Json) -> Result<Vec<Json>> {
        let ctx = Request(request);
        let plan: Plan = self
            .eval_async(chunk! {
                require "hooks/deps_upgrade_plan"
                return PLUGIN:DepsUpgradePlan($ctx)
            })
            .await?;
        Ok(plan.0)
    }

    /// Apply selected proposals to the files in the caller's working directory.
    pub async fn deps_upgrade_apply(&self, request: Json) -> Result<()> {
        let ctx = Request(request);
        self.eval_async(chunk! {
            require "hooks/deps_upgrade_apply"
            local ok, err = PLUGIN:DepsUpgradeApply($ctx)
            if ok ~= true then error(err or "DepsUpgradeApply must return true") end
        })
        .await
    }
}

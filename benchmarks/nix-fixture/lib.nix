let
  inherit (builtins)
    attrNames
    concatLists
    concatMap
    elem
    elemAt
    filter
    foldl'
    functionArgs
    genList
    head
    intersectAttrs
    isAttrs
    isBool
    isFunction
    isList
    isString
    length
    listToAttrs
    map
    match
    removeAttrs
    replaceStrings
    split
    stringLength
    substring
    tail
    ;
in
rec {
  inherit (builtins) concatMap;
  id = x: x;
  const = x: _: x;
  flip =
    f: a: b:
    f b a;
  pipe = foldl' (x: f: f x);
  nameValuePair = name: value: { inherit name value; };
  mapAttrs = builtins.mapAttrs;
  mapAttrs' = f: set: listToAttrs (map (n: f n set.${n}) (attrNames set));
  mapAttrsToList = f: set: map (n: f n set.${n}) (attrNames set);
  filterAttrs = pred: set: removeAttrs set (filter (n: !pred n set.${n}) (attrNames set));
  genAttrs = names: f: listToAttrs (map (n: nameValuePair n (f n)) names);
  optional = cond: x: if cond then [ x ] else [ ];
  optionals = cond: xs: if cond then xs else [ ];
  optionalString = cond: s: if cond then s else "";
  optionalAttrs = cond: set: if cond then set else { };
  concatStringsSep = builtins.concatStringsSep;
  concatMapStringsSep =
    sep: f: xs:
    concatStringsSep sep (map f xs);
  foldr =
    op: nul: list:
    let
      len = length list;
      go = n: if n == len then nul else op (elemAt list n) (go (n + 1));
    in
    go 0;
  unique = foldl' (acc: x: if elem x acc then acc else acc ++ [ x ]) [ ];
  toList = x: if isList x then x else [ x ];
  hasPrefix = prefix: s: substring 0 (stringLength prefix) s == prefix;
  hasSuffix =
    suffix: s:
    let
      n = stringLength s;
      m = stringLength suffix;
    in
    n >= m && substring (n - m) n s == suffix;
  removeSuffix =
    suffix: s: if hasSuffix suffix s then substring 0 (stringLength s - stringLength suffix) s else s;
  splitString = sep: s: filter isString (split (replaceStrings [ "." ] [ "\\." ] sep) s);
  versionAtLeast = a: b: builtins.compareVersions a b >= 0;
  escapeShellArg = s: "'${replaceStrings [ "'" ] [ "'\\''" ] (toString s)}'";

  # Merge sets key by key, descending while both sides are plain sets.
  recursiveUpdate =
    a: b:
    a
    // mapAttrs (
      n: v: if a ? ${n} && isAttrs a.${n} && isAttrs v && !(v ? drvPath) then recursiveUpdate a.${n} v else v
    ) b;

  fix =
    f:
    let
      x = f x;
    in
    x;
  composeExtensions =
    f: g: final: prev:
    let
      a = f final prev;
    in
    a // g final (prev // a);
  extends =
    overlay: f: final:
    let
      prev = f final;
    in
    prev // overlay final prev;
  composeMany = foldr composeExtensions (_: _: { });

  makeOverridable =
    f: args:
    let
      result = f args;
      redo = new: makeOverridable f (args // (if isFunction new then new args else new));
    in
    if isAttrs result then
      result
      // {
        override = redo;
        overrideAttrs = g: makeOverridable (a: (f a).overrideAttrs g) args;
      }
    else
      result;

  callPackageWith =
    scope: path: extra:
    let
      f = if isFunction path then path else import path;
      wanted = functionArgs f;
      found = intersectAttrs wanted scope // extra;
      missing = filter (n: !(wanted.${n} || found ? ${n})) (attrNames wanted);
    in
    if missing == [ ] then
      makeOverridable f found
    else
      throw "missing arguments: ${concatStringsSep ", " missing}";

  # A module system: options with types and defaults, prioritized definitions,
  # conditions, submodules and `config` as a fixed point.
  mkOption = { type, default ? null }@args: args // { _type = "option"; };
  mkOverride = priority: content: {
    _type = "override";
    inherit priority content;
  };
  mkDefault = mkOverride 1000;
  mkForce = mkOverride 50;
  mkIf = condition: content: {
    _type = "if";
    inherit condition content;
  };
  types = {
    bool = {
      check = isBool;
      merge = defs: foldl' (a: b: a || b) false defs;
    };
    str = {
      check = isString;
      merge = head;
    };
    lines = {
      check = isString;
      merge = concatStringsSep "\n";
    };
    listOf = elemType: {
      check = isList;
      merge = concatLists;
    };
    attrsOf = elemType: {
      check = isAttrs;
      merge =
        defs:
        genAttrs (unique (concatMap attrNames defs)) (
          n: mergeDefinitions elemType (map (d: d.${n}) (filter (d: d ? ${n}) defs))
        );
    };
    submodule = options: {
      check = isAttrs;
      merge = defs: mergeOptions options defs;
    };
  };
  isType = type: x: isAttrs x && x._type or null == type;
  discharge =
    def:
    if isType "if" def then
      optionals def.condition (discharge def.content)
    else if isType "override" def then
      [ { inherit (def) priority content; } ]
    else
      [
        {
          priority = 100;
          content = def;
        }
      ];
  mergeDefinitions =
    type: defs:
    let
      found = concatMap discharge defs;
      best = foldl' (p: d: if d.priority < p then d.priority else p) 9999 found;
      values = map (d: d.content) (filter (d: d.priority == best) found);
    in
    if builtins.all type.check values then type.merge values else throw "wrong type";
  pushDown =
    def:
    if isType "if" def then
      map (d: mapAttrs (_: v: mkIf def.condition v) d) (pushDown def.content)
    else
      [ def ];
  mergeOptions =
    options: defs:
    let
      plain = concatMap pushDown defs;
    in
    mapAttrs (
      name: option:
      let
        here = map (d: d.${name}) (filter (d: d ? ${name}) plain);
      in
      if isType "option" option then
        if concatMap discharge here == [ ] then option.default else mergeDefinitions option.type here
      else
        mergeOptions option here
    ) options;
  evalModules =
    { modules, pkgs }:
    let
      lib = import ./lib.nix;
      loaded = map (m: if isFunction m then m { inherit config lib pkgs; } else m) modules;
      options = foldl' recursiveUpdate { } (map (m: m.options or { }) loaded);
      config = mergeOptions options (map (m: m.config or { }) loaded);
    in
    config;
}

// lena-core/src/rules.rs

//! Standard and Targeted Recursive Datalog Rules for Leña.

/// Minimal ruleset for transitive call-graph traversal excluding external symbols.
pub const RULES_CALLS_INTERNAL_TRANSITIVE: &str = r"
[
  [(calls_internal ?caller ?callee)
   [?cs :entity/type :type/call-site]
   [?cs :call/caller ?caller]
   [?cs :call/callee ?callee]
   (not [?caller :symbol/external true])
   (not [?callee :symbol/external true])]

  [(calls_internal_transitive ?caller ?callee)
   (calls_internal ?caller ?callee)]

  [(calls_internal_transitive ?caller ?callee)
   (calls_internal ?caller ?intermediate)
   (calls_internal_transitive ?intermediate ?callee)]
]
";

/// Minimal ruleset for transitive call-graph traversal including external symbols.
pub const RULES_CALLS_ALL_TRANSITIVE: &str = r"
[
  [(calls_rule ?caller ?callee)
   [?cs :entity/type :type/call-site]
   [?cs :call/caller ?caller]
   [?cs :call/callee ?callee]]

  [(calls_transitive ?caller ?callee)
   [?cs :entity/type :type/call-site]
   [?cs :call/caller ?caller]
   [?cs :call/callee ?callee]]

  [(calls_transitive ?caller ?callee)
   [?cs :entity/type :type/call-site]
   [?cs :call/caller ?caller]
   [?cs :call/callee ?intermediate]
   (calls_transitive ?intermediate ?callee)]
]
";

/// Full predefined ruleset injected for ad-hoc user queries (`lena query`).
pub const STANDARD_RULES: &str = r"
[
  [(calls_rule ?caller ?callee)
   [?cs :entity/type :type/call-site]
   [?cs :call/caller ?caller]
   [?cs :call/callee ?callee]]

  [(calls_transitive ?caller ?callee)
   [?cs :entity/type :type/call-site]
   [?cs :call/caller ?caller]
   [?cs :call/callee ?callee]]

  [(calls_transitive ?caller ?callee)
   [?cs :entity/type :type/call-site]
   [?cs :call/caller ?caller]
   [?cs :call/callee ?intermediate]
   (calls_transitive ?intermediate ?callee)]

  [(calls_internal ?caller ?callee)
   [?cs :entity/type :type/call-site]
   [?cs :call/caller ?caller]
   [?cs :call/callee ?callee]
   (not [?caller :symbol/external true])
   (not [?callee :symbol/external true])]

  [(calls_internal_transitive ?caller ?callee)
   (calls_internal ?caller ?callee)]

  [(calls_internal_transitive ?caller ?callee)
   (calls_internal ?caller ?intermediate)
   (calls_internal_transitive ?intermediate ?callee)]

  [(parent_rule ?p ?c)
   [?c :parent/entity ?p]]

  [(parent_transitive ?p ?c)
   [?c :parent/entity ?p]]

  [(parent_transitive ?p ?c)
   [?intermediate :parent/entity ?p]
   (parent_transitive ?intermediate ?c)]
]
";

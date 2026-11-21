# CEL is an optional Rule expression, not the Rules File

Hundreds of Rules have to stay fast, and Backtest needs a real condition language. Scanning a wpilog per Rule would not scale; CEL also does not replace named aggregations like path resistance. A Rule keeps a named check (`last`, `always_true`, `path_resistance`, …) that fills a cached measurement, and may add a CEL `expr` on that cache. The Rules File stays YAML in the Deploy Directory. Existing `op` / `value` predicates remain so the template does not have to be rewritten on day one.

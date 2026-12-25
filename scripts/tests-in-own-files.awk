# Reads a unified diff of Rust files (with context lines) and refuses test code
# added to a source file. A test lives in a file of its own: under a tests/ or
# test/ directory, or in a file named tests.rs or *_test(s).rs.
#
# Refused in any other .rs file:
#   - an added `#[cfg(test)]` (also inside all(...) or any(...)), unless the item
#     it guards is a module declaration `mod name;`, which names a separate file;
#   - an added test attribute (`#[test]`, `#[tokio::test]`, `#[rstest]`, ...);
#   - an added inline `mod tests {`.
#
# usage: git diff -U3 <range> -- '*.rs' | awk -v hook=<name> -f tests-in-own-files.awk
function is_source(path) {
	return path !~ /(^|\/)tests?\// && path !~ /(^|\/|_)tests?\.rs$/
}
function refuse(at, what) {
	printf "%s: refused — %s:%d adds %s to a source file. Fix: put the test in a file of its own: tests/<name>.rs for the public interface, or a separate file the module declares with `#[cfg(test)] mod <name>;` (a #[path] may point it under tests/) when it needs private items.\n", hook, file, at, what
	bad = 1
}
function settle() {
	if (pending) { refuse(pending, "#[cfg(test)]"); pending = 0 }
}
/^diff --git / { settle(); hunk = 0; next }
!hunk && /^\+\+\+ / { file = substr($0, 5); sub(/^b\//, "", file); source = is_source(file); next }
/^@@ / { settle(); hunk = 1; match($0, /\+[0-9]+/); line = substr($0, RSTART + 1, RLENGTH - 1) + 0; next }
hunk && /^-/ { next }
hunk && (/^\+/ || /^ /) {
	added = (substr($0, 1, 1) == "+")
	text = substr($0, 2)
	if (source) {
		if (pending) {
			if (text ~ /^[ \t]*$/ || text ~ /^[ \t]*#\[/ || text ~ /^[ \t]*\/\//) {
				# blank, another attribute or a comment: the guarded item comes later
			} else if (text ~ /^[ \t]*(pub(\([a-z: ]+\))?[ \t]+)?mod[ \t]+[A-Za-z0-9_]+[ \t]*;/) {
				pending = 0
			} else {
				settle()
			}
		}
		if (added) {
			if (text ~ /^[ \t]*#\[cfg\((all\(|any\()?[ \t]*test[ \t]*[,)]/) {
				settle(); pending = line
			} else if (text ~ /^[ \t]*#\[([a-z_]+::)*(test|rstest|test_case|proptest)[\](]/) {
				refuse(line, "a test")
			} else if (text ~ /^[ \t]*mod tests[ \t]*\{/) {
				refuse(line, "an inline test module")
			}
		}
	}
	line++
	next
}
END { settle(); exit bad }

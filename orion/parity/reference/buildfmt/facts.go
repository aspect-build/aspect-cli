package main

// Facts about the linked buildtools release that make up its formatting
// profile, for crates/starlark-cst/tools/sync.py: the rule tables, read from the
// linked `tables` package, and the policy the `build` package keeps in code,
// read from its source with go/ast. A source shape the reader does not know is an error
// naming the construct, so a change upstream surfaces instead of being misread.

import (
	"bytes"
	"encoding/json"
	"fmt"
	"go/ast"
	"go/parser"
	"go/printer"
	"go/token"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"

	"github.com/bazel-contrib/buildtools/v10/tables"
)

type facts struct {
	Tables     map[string]any      `json:"tables"`
	TableRefs  []string            `json:"table_refs"`
	FileTypes  []string            `json:"file_type_names"`
	Rewrites   []rewriteFact       `json:"rewrites"`
	Layouts    map[string][]string `json:"layouts"`
	NameRules  [][3]string         `json:"file_types"`
	Groupings  map[string][]string `json:"keep_together"`
	Compact    map[string][]string `json:"compact_calls"`
	CompactFns map[string][]string `json:"compact_call_predicates"`
}

type rewriteFact struct {
	Name  string   `json:"name"`
	Fn    string   `json:"fn"`
	Scope []string `json:"scope"`
}

func trueKeys(m map[string]bool) []string {
	out := []string{}
	for k, v := range m {
		if v {
			out = append(out, k)
		}
	}
	sort.Strings(out)
	return out
}

type source struct {
	fset  *token.FileSet
	files map[string]*ast.File
	types []string // file type constant names, in value order (1 << i)
}

func (s *source) text(n ast.Node) string {
	var b bytes.Buffer
	printer.Fprint(&b, s.fset, n)
	return b.String()
}

func (s *source) fail(n ast.Node, format string, args ...any) {
	fmt.Fprintf(os.Stderr, "buildfmt -facts: %s: %s\n", s.fset.Position(n.Pos()), fmt.Sprintf(format, args...))
	os.Exit(1)
}

func (s *source) funcDecl(file, name string) *ast.FuncDecl {
	for _, d := range s.files[file].Decls {
		if f, ok := d.(*ast.FuncDecl); ok && f.Name.Name == name {
			return f
		}
	}
	fmt.Fprintf(os.Stderr, "buildfmt -facts: no func %s in %s\n", name, file)
	os.Exit(1)
	return nil
}

// typeName is the profile name of a file type constant: `TypeModule` -> `module`.
func (s *source) typeName(n ast.Expr) string {
	id, ok := n.(*ast.Ident)
	if !ok || !strings.HasPrefix(id.Name, "Type") {
		s.fail(n, "expected a file type constant, got %s", s.text(n))
	}
	for _, t := range s.types {
		if t == id.Name {
			return strings.ToLower(strings.TrimPrefix(t, "Type"))
		}
	}
	s.fail(n, "unknown file type %s", id.Name)
	return ""
}

func (s *source) readTypes() {
	for _, d := range s.files["lex.go"].Decls {
		g, ok := d.(*ast.GenDecl)
		if !ok || g.Tok != token.CONST {
			continue
		}
		first, ok := g.Specs[0].(*ast.ValueSpec)
		if !ok || len(first.Names) != 1 || first.Names[0].Name != "TypeDefault" {
			continue
		}
		if s.text(first.Type) != "FileType" || len(first.Values) != 1 || s.text(first.Values[0]) != "1 << iota" {
			s.fail(first, "file types are not `FileType = 1 << iota`")
		}
		for _, spec := range g.Specs {
			v := spec.(*ast.ValueSpec)
			if len(v.Names) != 1 || (v != first && len(v.Values) != 0) {
				s.fail(v, "unexpected file type constant")
			}
			s.types = append(s.types, v.Names[0].Name)
		}
		return
	}
	fmt.Fprintln(os.Stderr, "buildfmt -facts: no FileType constants in lex.go")
	os.Exit(1)
}

// scope evaluates a rewrite scope: a file type, a scope constant or their `|`.
func (s *source) scope(n ast.Expr, consts map[string]ast.Expr) []string {
	switch n := n.(type) {
	case *ast.BinaryExpr:
		if n.Op != token.OR {
			s.fail(n, "unexpected scope operator %s", n.Op)
		}
		return append(s.scope(n.X, consts), s.scope(n.Y, consts)...)
	case *ast.Ident:
		if v, ok := consts[n.Name]; ok {
			return s.scope(v, consts)
		}
		return []string{s.typeName(n)}
	case *ast.ParenExpr:
		return s.scope(n.X, consts)
	}
	s.fail(n, "unexpected scope %s", s.text(n))
	return nil
}

func (s *source) rewrites() []rewriteFact {
	consts := map[string]ast.Expr{}
	var list *ast.CompositeLit
	for _, d := range s.files["rewrite.go"].Decls {
		g, ok := d.(*ast.GenDecl)
		if !ok {
			continue
		}
		for _, spec := range g.Specs {
			v, ok := spec.(*ast.ValueSpec)
			if !ok {
				continue
			}
			for i, name := range v.Names {
				if g.Tok == token.CONST && strings.HasPrefix(name.Name, "scope") && i < len(v.Values) {
					consts[name.Name] = v.Values[i]
				}
				if g.Tok == token.VAR && name.Name == "rewrites" {
					list = v.Values[i].(*ast.CompositeLit)
				}
			}
		}
	}
	if list == nil {
		fmt.Fprintln(os.Stderr, "buildfmt -facts: no `rewrites` table in rewrite.go")
		os.Exit(1)
	}
	out := []rewriteFact{}
	for _, e := range list.Elts {
		c, ok := e.(*ast.CompositeLit)
		if !ok || len(c.Elts) != 3 {
			s.fail(e, "unexpected rewrite entry %s", s.text(e))
		}
		lit, ok := c.Elts[0].(*ast.BasicLit)
		fn, ok2 := c.Elts[1].(*ast.Ident)
		if !ok || !ok2 || lit.Kind != token.STRING {
			s.fail(e, "unexpected rewrite entry %s", s.text(e))
		}
		name, _ := strconv.Unquote(lit.Value)
		scope := s.scope(c.Elts[2], consts)
		sort.Strings(scope)
		out = append(out, rewriteFact{Name: name, Fn: fn.Name, Scope: scope})
	}
	return out
}

// layouts reads formattingMode: the file types it prints as BUILD files.
func (s *source) layouts() map[string][]string {
	f := s.funcDecl("print.go", "formattingMode")
	if len(f.Body.List) != 1 {
		s.fail(f, "formattingMode is not a single switch")
	}
	sw, ok := f.Body.List[0].(*ast.SwitchStmt)
	if !ok || s.text(sw.Tag) != "p.fileType" {
		s.fail(f, "formattingMode does not switch on p.fileType")
	}
	out := map[string][]string{"declarative": {}}
	for _, c := range sw.Body.List {
		cc := c.(*ast.CaseClause)
		if len(cc.Body) != 1 {
			s.fail(cc, "unexpected formattingMode case")
		}
		ret, ok := cc.Body[0].(*ast.ReturnStmt)
		if !ok || len(ret.Results) != 1 {
			s.fail(cc, "unexpected formattingMode case")
		}
		switch s.text(ret.Results[0]) {
		case "TypeBuild":
			for _, t := range cc.List {
				out["declarative"] = append(out["declarative"], s.typeName(t))
			}
		case "TypeDefault":
		default:
			s.fail(ret, "formattingMode returns %s", s.text(ret.Results[0]))
		}
	}
	return out
}

// nameRules interprets getFileType: the rules of its conditions in order.
func (s *source) nameRules() [][3]string {
	f := s.funcDecl("lex.go", "getFileType")
	prelude := map[string]bool{
		"if filename == \"\" {\n\treturn TypeDefault\n}":                                         true,
		"basename := strings.ToLower(filepath.Base(filename))":                                   true,
		"if strings.HasSuffix(basename, \".oss\") {\n\tbasename = basename[:len(basename)-4]\n}": true,
		"ext := filepath.Ext(basename)":                                                          true,
		"base := basename[:len(basename)-len(ext)]":                                              true,
		"return TypeDefault":                                                                     true,
	}
	out := [][3]string{}
	var cond func(n ast.Expr, ty string)
	cond = func(n ast.Expr, ty string) {
		switch n := n.(type) {
		case *ast.BinaryExpr:
			if n.Op == token.LOR {
				cond(n.X, ty)
				cond(n.Y, ty)
				return
			}
			lit, ok := n.Y.(*ast.BasicLit)
			if n.Op == token.EQL && ok {
				v, _ := strconv.Unquote(lit.Value)
				switch s.text(n.X) {
				case "basename":
					out = append(out, [3]string{"name", v, ty})
					return
				case "ext":
					out = append(out, [3]string{"ext", v, ty})
					return
				case "base":
					out = append(out, [3]string{"stem", v, ty})
					return
				}
			}
		case *ast.CallExpr:
			if len(n.Args) == 2 {
				lit, ok := n.Args[1].(*ast.BasicLit)
				if ok {
					v, _ := strconv.Unquote(lit.Value)
					switch s.text(n.Fun) + "(" + s.text(n.Args[0]) + ")" {
					case "strings.HasSuffix(basename)":
						out = append(out, [3]string{"suffix", v, ty})
						return
					case "strings.HasPrefix(base)":
						out = append(out, [3]string{"stem_prefix", v, ty})
						return
					}
				}
			}
		}
		s.fail(n, "getFileType condition %s is not a known file name test", s.text(n))
	}
	returns := func(body []ast.Stmt) string {
		if len(body) != 1 {
			s.fail(f, "getFileType branch is not a single return")
		}
		ret, ok := body[0].(*ast.ReturnStmt)
		if !ok || len(ret.Results) != 1 {
			s.fail(body[0], "getFileType branch is not a single return")
		}
		return s.typeName(ret.Results[0])
	}
	for _, st := range f.Body.List {
		if prelude[s.text(st)] {
			continue
		}
		switch st := st.(type) {
		case *ast.IfStmt:
			if st.Init != nil || st.Else != nil {
				s.fail(st, "unexpected getFileType if")
			}
			cond(st.Cond, returns(st.Body.List))
		case *ast.SwitchStmt:
			for _, c := range st.Body.List {
				cc := c.(*ast.CaseClause)
				ty := returns(cc.Body)
				for _, e := range cc.List {
					if st.Tag == nil {
						cond(e, ty)
					} else if s.text(st.Tag) == "ext" {
						lit, ok := e.(*ast.BasicLit)
						if !ok {
							s.fail(e, "unexpected extension case")
						}
						v, _ := strconv.Unquote(lit.Value)
						out = append(out, [3]string{"ext", v, ty})
					} else {
						s.fail(st, "getFileType switches on %s", s.text(st.Tag))
					}
				}
			}
		default:
			s.fail(st, "getFileType has an unknown statement:\n%s", s.text(st))
		}
	}
	return out
}

// conjuncts flattens a chain of &&.
func conjuncts(n ast.Expr) []ast.Expr {
	if b, ok := n.(*ast.BinaryExpr); ok && b.Op == token.LAND {
		return append(conjuncts(b.X), conjuncts(b.Y)...)
	}
	return []ast.Expr{n}
}

// fileTypeCondition splits `p.fileType == TypeX && rest` into X and rest.
func (s *source) fileTypeCondition(n ast.Expr) (string, []ast.Expr) {
	parts := conjuncts(n)
	for i, p := range parts {
		if b, ok := p.(*ast.BinaryExpr); ok && b.Op == token.EQL && s.text(b.X) == "p.fileType" {
			rest := append(append([]ast.Expr{}, parts[:i]...), parts[i+1:]...)
			return s.typeName(b.Y), rest
		}
	}
	return "", nil
}

// groupings reads compactStmt: the conditions under which a file type keeps two
// statements together, as Go source.
func (s *source) groupings() map[string][]string {
	f := s.funcDecl("print.go", "compactStmt")
	out := map[string][]string{}
	var walk func(st ast.Stmt)
	walk = func(st ast.Stmt) {
		i, ok := st.(*ast.IfStmt)
		if !ok {
			return
		}
		if ty, rest := s.fileTypeCondition(i.Cond); ty != "" {
			if len(i.Body.List) != 1 || s.text(i.Body.List[0]) != "return true" {
				s.fail(i, "a file type condition of compactStmt does not return true")
			}
			texts := []string{}
			for _, r := range rest {
				texts = append(texts, s.text(r))
			}
			out[ty] = append(out[ty], strings.Join(texts, " && "))
		}
		if i.Else != nil {
			walk(i.Else)
		}
	}
	for _, st := range f.Body.List {
		walk(st)
	}
	return out
}

// compactCalls reads the call case of printer.expr: the file types whose listed
// calls print compactly exactly when written on one line, with the predicate
// functions that pick the calls and the call names each compares against.
func (s *source) compactCalls() (map[string][]string, map[string][]string) {
	f := s.funcDecl("print.go", "expr")
	calls, preds := map[string][]string{}, map[string][]string{}
	ast.Inspect(f, func(n ast.Node) bool {
		i, ok := n.(*ast.IfStmt)
		if !ok {
			return true
		}
		ty, rest := s.fileTypeCondition(i.Cond)
		if ty == "" || !strings.Contains(s.text(i.Body), "forceCompact =") {
			return true
		}
		if len(rest) != 1 {
			s.fail(i, "unexpected compact call condition")
		}
		var disj func(e ast.Expr)
		disj = func(e ast.Expr) {
			switch e := e.(type) {
			case *ast.ParenExpr:
				disj(e.X)
			case *ast.BinaryExpr:
				if e.Op != token.LOR {
					s.fail(e, "unexpected compact call condition")
				}
				disj(e.X)
				disj(e.Y)
			case *ast.CallExpr:
				fn := s.text(e.Fun)
				names := s.comparedNames(s.funcDecl("print.go", fn))
				preds[fn] = names
				calls[ty] = append(calls[ty], names...)
			default:
				s.fail(e, "unexpected compact call condition")
			}
		}
		disj(rest[0])
		return true
	})
	return calls, preds
}

// comparedNames are the string literals a predicate compares an identifier's
// name with: `ident.Name == "bazel_dep"`.
func (s *source) comparedNames(f *ast.FuncDecl) []string {
	out := []string{}
	ast.Inspect(f, func(n ast.Node) bool {
		b, ok := n.(*ast.BinaryExpr)
		if !ok || b.Op != token.EQL {
			return true
		}
		sel, ok := b.X.(*ast.SelectorExpr)
		lit, ok2 := b.Y.(*ast.BasicLit)
		if ok && ok2 && sel.Sel.Name == "Name" && lit.Kind == token.STRING {
			v, _ := strconv.Unquote(lit.Value)
			out = append(out, v)
		}
		return true
	})
	if len(out) == 0 {
		s.fail(f, "%s compares no call names", f.Name.Name)
	}
	return out
}

// tableRefs are the `tables.X` the build package reads outside tests.
func (s *source) tableRefs() []string {
	seen := map[string]bool{}
	for _, f := range s.files {
		ast.Inspect(f, func(n ast.Node) bool {
			if sel, ok := n.(*ast.SelectorExpr); ok {
				if id, ok := sel.X.(*ast.Ident); ok && id.Name == "tables" {
					seen[sel.Sel.Name] = true
				}
			}
			return true
		})
	}
	out := []string{}
	for k := range seen {
		out = append(out, k)
	}
	sort.Strings(out)
	return out
}

// printFacts writes the facts of the buildtools source in `dir` (its module
// root) as JSON to stdout.
func printFacts(dir string) {
	s := &source{fset: token.NewFileSet(), files: map[string]*ast.File{}}
	paths, _ := filepath.Glob(filepath.Join(dir, "build", "*.go"))
	for _, p := range paths {
		if strings.HasSuffix(p, "_test.go") {
			continue
		}
		f, err := parser.ParseFile(s.fset, p, nil, parser.ParseComments)
		if err != nil {
			fmt.Fprintf(os.Stderr, "buildfmt -facts: %v\n", err)
			os.Exit(1)
		}
		s.files[filepath.Base(p)] = f
	}
	s.readTypes()
	names := []string{}
	for _, t := range s.types {
		names = append(names, strings.ToLower(strings.TrimPrefix(t, "Type")))
	}
	compact, preds := s.compactCalls()
	out := facts{
		Tables: map[string]any{
			"label_args":                          trueKeys(tables.IsLabelArg),
			"label_denylist":                      trueKeys(tables.LabelDenylist),
			"sortable_list_args":                  trueKeys(tables.IsSortableListArg),
			"sortable_denylist":                   trueKeys(tables.SortableDenylist),
			"sortable_allowlist":                  trueKeys(tables.SortableAllowlist),
			"name_priority":                       tables.NamePriority,
			"strip_label_leading_slashes":         tables.StripLabelLeadingSlashes,
			"shorten_absolute_labels_to_relative": tables.ShortenAbsoluteLabelsToRelative,
			"module_overrides":                    trueKeys(tables.IsModuleOverride),
		},
		TableRefs:  s.tableRefs(),
		FileTypes:  names,
		Rewrites:   s.rewrites(),
		Layouts:    s.layouts(),
		NameRules:  s.nameRules(),
		Groupings:  s.groupings(),
		Compact:    compact,
		CompactFns: preds,
	}
	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	enc.Encode(out)
}

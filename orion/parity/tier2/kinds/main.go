// Command kinds derives, from Go source, the rule kinds that each pinned reference
// BUILD file generator generates and the Gazelle KindInfo attribute sets of each
// kind. gen.sh drives it and writes orion/parity/tier2/kinds.json.
//
// sources.json names, per reference binary and per Orion language, the source
// repository, commit and version, and the directory of the Go package that
// implements the language. For each entry the program parses the package's
// non-test files that build for linux/amd64 with go/parser, finds the package's
// Kinds() method (result type []rule.KindInfo or map[string]rule.KindInfo) and
// evaluates it with a small interpreter over the Go AST. The table holds exactly
// what that call returns. Its "skipped" map, the languages of a reference that the
// table does not cover and why, is copied from sources.json.
//
// The interpreter covers the subset these methods use: package-level constants
// (typed, chained and iota) and variables, composite literals with elided element
// types, local variables, function literals and package functions, if, range over
// slices, make, len, append, delete and maps.Copy. Anything else, including a
// reference into another package, fails with its file:line, so the table never
// holds a guessed value. KindInfo fields other than the six the table records (for
// example LoadedFrom) are not evaluated.
//
// Checks that keep the result honest:
//   - Every KindInfo composite literal in the package must be reached while
//     evaluating Kinds(). One that is not (a kind only some other code path uses)
//     fails with its position, so no kind is dropped silently.
//   - No function in the package may assign to, delete from or copy into a
//     package-level variable that Kinds() read, since the value at run time could
//     then differ from the initializer evaluated here.
//   - Each checkout's .git/HEAD must hold the pinned commit.
//
// Usage:
//
//	kinds checkouts SOURCES
//	    Print one line "DIR URL COMMIT" per distinct checkout SOURCES needs.
//	kinds generate -src DIR SOURCES
//	    Read each checkout from DIR/<DIR> and write the table to stdout.
package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"go/ast"
	"go/build"
	"go/parser"
	"go/token"
	"go/types"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
)

const generatedBy = "orion/parity/tier2/kinds/gen.sh"

var ruleImportPaths = map[string]bool{
	"github.com/bazelbuild/bazel-gazelle/rule":       true,
	"github.com/bazel-contrib/bazel-gazelle/v2/rule": true,
}

var (
	commitRE       = regexp.MustCompile(`^[0-9a-f]{40}$`)
	majorVersionRE = regexp.MustCompile(`^v[0-9]+$`)
)

func main() {
	if err := run(os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, "kinds:", err)
		os.Exit(1)
	}
}

func run(args []string) error {
	if len(args) == 0 {
		return errors.New("usage: kinds checkouts SOURCES | kinds generate -src DIR SOURCES")
	}
	switch args[0] {
	case "checkouts":
		if len(args) != 2 {
			return errors.New("usage: kinds checkouts SOURCES")
		}
		return printCheckouts(args[1])
	case "generate":
		fs := flag.NewFlagSet("generate", flag.ContinueOnError)
		src := fs.String("src", "", "directory holding the checkouts")
		if err := fs.Parse(args[1:]); err != nil {
			return err
		}
		if *src == "" || fs.NArg() != 1 {
			return errors.New("usage: kinds generate -src DIR SOURCES")
		}
		return generate(*src, fs.Arg(0))
	}
	return fmt.Errorf("unknown command %q", args[0])
}

// sources is the shape of sources.json.
type sources struct {
	References map[string]map[string]source `json:"references"`
	Skipped    map[string]map[string]string `json:"skipped"`
}

// source pins the Go package that implements one language of one reference.
// PinnedBy says where the pin comes from; Receiver, when set, names the type whose
// Kinds() method to evaluate if the package has several.
type source struct {
	BinaryLanguage string `json:"binary_language"`
	Repo           string `json:"repo"`
	Version        string `json:"version"`
	Commit         string `json:"commit"`
	Package        string `json:"package"`
	Receiver       string `json:"receiver,omitempty"`
	PinnedBy       string `json:"pinned_by"`
}

type table struct {
	Version     int                               `json:"version"`
	GeneratedBy string                            `json:"generated_by"`
	References  map[string]map[string]languageOut `json:"references"`
	Skipped     map[string]map[string]string      `json:"skipped,omitempty"`
}

type languageOut struct {
	BinaryLanguage string             `json:"binary_language"`
	Source         sourceOut          `json:"source"`
	Kinds          map[string]kindOut `json:"kinds"`
}

type sourceOut struct {
	Repo    string   `json:"repo"`
	Version string   `json:"version"`
	Commit  string   `json:"commit"`
	Files   []string `json:"files"`
}

type kindOut struct {
	MatchAny   bool     `json:"match_any"`
	MatchAttrs []string `json:"match_attrs"`
	NonEmpty   []string `json:"non_empty"`
	Substitute []string `json:"substitute"`
	Mergeable  []string `json:"mergeable"`
	Resolve    []string `json:"resolve"`
}

func readSources(path string) (*sources, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.DisallowUnknownFields()
	var s sources
	if err := dec.Decode(&s); err != nil {
		return nil, fmt.Errorf("%s: %w", path, err)
	}
	for ref, langs := range s.References {
		for lang, src := range langs {
			switch {
			case src.BinaryLanguage == "" || src.Version == "" || src.PinnedBy == "":
				return nil, fmt.Errorf("%s: %s/%s: binary_language, version and pinned_by are required", path, ref, lang)
			case !strings.HasPrefix(src.Repo, "https://"):
				return nil, fmt.Errorf("%s: %s/%s: repo %q is not an https URL", path, ref, lang, src.Repo)
			case !commitRE.MatchString(src.Commit):
				return nil, fmt.Errorf("%s: %s/%s: commit %q is not 40 lowercase hex digits", path, ref, lang, src.Commit)
			case src.Package == "" || filepath.IsAbs(src.Package) || strings.Contains(src.Package, ".."):
				return nil, fmt.Errorf("%s: %s/%s: package %q is not a relative path inside the repo", path, ref, lang, src.Package)
			}
		}
	}
	return &s, nil
}

// checkoutDir is the directory name of the checkout of repo at commit.
func checkoutDir(repo, commit string) string {
	return strings.ReplaceAll(strings.TrimPrefix(repo, "https://"), "/", "_") + "@" + commit
}

func printCheckouts(path string) error {
	s, err := readSources(path)
	if err != nil {
		return err
	}
	lines := map[string]bool{}
	for _, langs := range s.References {
		for _, src := range langs {
			lines[fmt.Sprintf("%s %s %s", checkoutDir(src.Repo, src.Commit), src.Repo, src.Commit)] = true
		}
	}
	for _, l := range sortedKeys(lines) {
		fmt.Println(l)
	}
	return nil
}

func generate(srcDir, path string) error {
	s, err := readSources(path)
	if err != nil {
		return err
	}
	out := table{
		Version:     1,
		GeneratedBy: generatedBy,
		References:  map[string]map[string]languageOut{},
		Skipped:     s.Skipped,
	}
	for _, ref := range sortedKeys(s.References) {
		out.References[ref] = map[string]languageOut{}
		for _, lang := range sortedKeys(s.References[ref]) {
			src := s.References[ref][lang]
			root := filepath.Join(srcDir, checkoutDir(src.Repo, src.Commit))
			head, err := os.ReadFile(filepath.Join(root, ".git", "HEAD"))
			if err != nil {
				return fmt.Errorf("%s/%s: %w", ref, lang, err)
			}
			if got := strings.TrimSpace(string(head)); got != src.Commit {
				return fmt.Errorf("%s/%s: %s is at %q, want %s", ref, lang, root, got, src.Commit)
			}
			kinds, files, err := extract(root, src.Package, src.Receiver)
			if err != nil {
				return fmt.Errorf("%s/%s: %w", ref, lang, err)
			}
			out.References[ref][lang] = languageOut{
				BinaryLanguage: src.BinaryLanguage,
				Source:         sourceOut{Repo: src.Repo, Version: src.Version, Commit: src.Commit, Files: files},
				Kinds:          kinds,
			}
		}
	}
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", "  ")
	if err := enc.Encode(out); err != nil {
		return err
	}
	_, err = os.Stdout.Write(buf.Bytes())
	return err
}

// extract evaluates the Kinds() method of the package at root/rel and returns the
// kinds it returns, plus the repo-relative files of the KindInfo literals that
// built them.
func extract(root, rel, receiver string) (kinds map[string]kindOut, files []string, err error) {
	p, err := loadPackage(root, rel)
	if err != nil {
		return nil, nil, err
	}
	defer func() {
		if r := recover(); r != nil {
			e, ok := r.(evalError)
			if !ok {
				panic(r)
			}
			err = errors.New(string(e))
		}
	}()
	kinds = p.evalKinds(receiver)
	p.checkAllReached()
	p.checkReadVarsUnmutated()
	for f := range p.reachedFiles {
		files = append(files, f)
	}
	sort.Strings(files)
	return kinds, files, nil
}

// evalError is the panic value of a failed evaluation; its text starts with the
// file:line of the construct that could not be evaluated.
type evalError string

type tkind int

const (
	tString tkind = iota
	tBool
	tInt
	tKindInfo
	tSlice
	tMap
	tFunc
)

type typ struct {
	k         tkind
	key, elem *typ
}

var (
	stringT   = &typ{k: tString}
	boolT     = &typ{k: tBool}
	intT      = &typ{k: tInt}
	kindInfoT = &typ{k: tKindInfo}
	funcT     = &typ{k: tFunc}
)

// kindInfoFields maps each KindInfo field the table records to its type.
var kindInfoFields = map[string]*typ{
	"Name":            stringT,
	"MatchAny":        boolT,
	"MatchAttrs":      {k: tSlice, elem: stringT},
	"NonEmptyAttrs":   {k: tMap, key: stringT, elem: boolT},
	"SubstituteAttrs": {k: tMap, key: stringT, elem: boolT},
	"MergeableAttrs":  {k: tMap, key: stringT, elem: boolT},
	"ResolveAttrs":    {k: tMap, key: stringT, elem: boolT},
}

type sliceVal struct {
	t     *typ
	elems []any
}

// mapVal is a map value; a nil m is Go's nil map.
type mapVal struct {
	t *typ
	m map[any]any
}

// structVal is a KindInfo value; a missing field holds its zero value.
type structVal struct {
	fields map[string]any
}

type closure struct {
	ftype *ast.FuncType
	body  *ast.BlockStmt
	env   *env
}

type nilVal struct{}

// receiverVal stands for the receiver of the evaluated Kinds() method.
type receiverVal struct{}

type env struct {
	vars   map[string]*any
	parent *env
	file   *ast.File
}

func (e *env) child() *env {
	return &env{vars: map[string]*any{}, parent: e, file: e.file}
}

func (e *env) lookup(name string) (*any, bool) {
	for ; e != nil; e = e.parent {
		if v, ok := e.vars[name]; ok {
			return v, true
		}
	}
	return nil, false
}

func (e *env) define(name string, v any) {
	if name != "_" {
		e.vars[name] = &v
	}
}

type decl struct {
	file *ast.File
	typ  ast.Expr
	val  ast.Expr
	iota int
	pos  ast.Node
}

type pkg struct {
	fset    *token.FileSet
	root    string
	files   []*ast.File
	imports map[*ast.File]map[string]string
	consts  map[string]decl
	vars    map[string]decl
	types   map[string]decl
	funcs   map[string]*ast.FuncDecl
	methods []*ast.FuncDecl

	varVals      map[string]any
	varBusy      map[string]bool
	typeBusy     map[string]bool
	readVars     map[string]bool
	reached      map[token.Pos]bool
	reachedFiles map[string]bool
	depth        int
}

// loadPackage parses the non-test Go files of root/rel that build for linux/amd64.
func loadPackage(root, rel string) (*pkg, error) {
	dir := filepath.Join(root, filepath.FromSlash(rel))
	entries, err := os.ReadDir(dir)
	if err != nil {
		return nil, err
	}
	ctx := build.Default
	ctx.GOOS, ctx.GOARCH, ctx.CgoEnabled, ctx.GOPATH = "linux", "amd64", true, ""
	p := &pkg{
		fset:         token.NewFileSet(),
		root:         root,
		imports:      map[*ast.File]map[string]string{},
		consts:       map[string]decl{},
		vars:         map[string]decl{},
		types:        map[string]decl{},
		funcs:        map[string]*ast.FuncDecl{},
		varVals:      map[string]any{},
		varBusy:      map[string]bool{},
		typeBusy:     map[string]bool{},
		readVars:     map[string]bool{},
		reached:      map[token.Pos]bool{},
		reachedFiles: map[string]bool{},
	}
	pkgName := ""
	for _, ent := range entries {
		name := ent.Name()
		if ent.IsDir() || !strings.HasSuffix(name, ".go") || strings.HasSuffix(name, "_test.go") {
			continue
		}
		if ok, err := ctx.MatchFile(dir, name); err != nil {
			return nil, err
		} else if !ok {
			continue
		}
		f, err := parser.ParseFile(p.fset, filepath.Join(dir, name), nil, parser.SkipObjectResolution)
		if err != nil {
			return nil, err
		}
		if pkgName == "" {
			pkgName = f.Name.Name
		} else if f.Name.Name != pkgName {
			return nil, fmt.Errorf("%s: package %s and %s in one directory", dir, pkgName, f.Name.Name)
		}
		p.addFile(f)
	}
	if len(p.files) == 0 {
		return nil, fmt.Errorf("%s: no Go files", dir)
	}
	return p, nil
}

func (p *pkg) addFile(f *ast.File) {
	p.files = append(p.files, f)
	imps := map[string]string{}
	for _, spec := range f.Imports {
		path, _ := strconv.Unquote(spec.Path.Value)
		name := ""
		if spec.Name != nil {
			name = spec.Name.Name
		} else {
			parts := strings.Split(path, "/")
			name = parts[len(parts)-1]
			if majorVersionRE.MatchString(name) && len(parts) > 1 {
				name = parts[len(parts)-2]
			}
		}
		imps[name] = path
	}
	p.imports[f] = imps
	for _, d := range f.Decls {
		switch d := d.(type) {
		case *ast.FuncDecl:
			if d.Recv != nil {
				p.methods = append(p.methods, d)
			} else if d.Name.Name != "init" {
				p.funcs[d.Name.Name] = d
			}
		case *ast.GenDecl:
			var lastType ast.Expr
			var lastVals []ast.Expr
			for i, spec := range d.Specs {
				switch s := spec.(type) {
				case *ast.TypeSpec:
					p.types[s.Name.Name] = decl{file: f, typ: s.Type, pos: s}
				case *ast.ValueSpec:
					typ, vals := s.Type, s.Values
					if d.Tok == token.CONST && len(vals) == 0 {
						typ, vals = lastType, lastVals
					}
					lastType, lastVals = typ, vals
					for j, n := range s.Names {
						dc := decl{file: f, typ: typ, iota: i, pos: n}
						if len(vals) == len(s.Names) {
							dc.val = vals[j]
						} else if len(vals) != 0 {
							dc.val = &ast.BadExpr{From: n.Pos(), To: n.End()}
						}
						if d.Tok == token.CONST {
							p.consts[n.Name] = dc
						} else {
							p.vars[n.Name] = dc
						}
					}
				}
			}
		}
	}
}

func (p *pkg) where(n ast.Node) string {
	pos := p.fset.Position(n.Pos())
	rel, err := filepath.Rel(p.root, pos.Filename)
	if err != nil {
		rel = pos.Filename
	}
	return fmt.Sprintf("%s:%d", filepath.ToSlash(rel), pos.Line)
}

func (p *pkg) fail(n ast.Node, format string, args ...any) {
	panic(evalError(p.where(n) + ": " + fmt.Sprintf(format, args...)))
}

func (p *pkg) importPath(f *ast.File, name string) (string, bool) {
	path, ok := p.imports[f][name]
	return path, ok
}

// inPackageScope reports whether name is declared at package level.
func (p *pkg) inPackageScope(name string) bool {
	_, c := p.consts[name]
	_, v := p.vars[name]
	_, t := p.types[name]
	_, f := p.funcs[name]
	return c || v || t || f
}

// importName reports whether name, read in e, refers to an imported package.
func (p *pkg) importName(e *env, name string) (string, bool) {
	if _, local := e.lookup(name); local || p.inPackageScope(name) {
		return "", false
	}
	return p.importPath(e.file, name)
}

func (p *pkg) typeOf(f *ast.File, x ast.Expr) *typ {
	switch x := x.(type) {
	case *ast.ParenExpr:
		return p.typeOf(f, x.X)
	case *ast.Ident:
		switch x.Name {
		case "string":
			return stringT
		case "bool":
			return boolT
		case "int":
			return intT
		}
		if d, ok := p.types[x.Name]; ok {
			if p.typeBusy[x.Name] {
				p.fail(x, "recursive type %s", x.Name)
			}
			p.typeBusy[x.Name] = true
			defer delete(p.typeBusy, x.Name)
			return p.typeOf(d.file, d.typ)
		}
	case *ast.SelectorExpr:
		if id, ok := x.X.(*ast.Ident); ok && x.Sel.Name == "KindInfo" {
			if path, ok := p.importPath(f, id.Name); ok && ruleImportPaths[path] {
				return kindInfoT
			}
		}
	case *ast.ArrayType:
		if x.Len == nil {
			return &typ{k: tSlice, elem: p.typeOf(f, x.Elt)}
		}
	case *ast.MapType:
		return &typ{k: tMap, key: p.typeOf(f, x.Key), elem: p.typeOf(f, x.Value)}
	case *ast.FuncType:
		return funcT
	}
	p.fail(x, "unsupported type %s", types.ExprString(x))
	return nil
}

// tryTypeOf is typeOf that returns nil instead of failing.
func (p *pkg) tryTypeOf(f *ast.File, x ast.Expr) (t *typ) {
	defer func() {
		if r := recover(); r != nil {
			if _, ok := r.(evalError); !ok {
				panic(r)
			}
			t = nil
		}
	}()
	return p.typeOf(f, x)
}

func zero(t *typ) any {
	switch t.k {
	case tString:
		return ""
	case tBool:
		return false
	case tInt:
		return 0
	case tKindInfo:
		return &structVal{fields: map[string]any{}}
	case tSlice:
		return &sliceVal{t: t}
	case tMap:
		return &mapVal{t: t}
	}
	return nilVal{}
}

// copyVal gives a struct value its own fields, as Go copies structs on assignment.
func copyVal(v any) any {
	if s, ok := v.(*structVal); ok {
		c := &structVal{fields: make(map[string]any, len(s.fields))}
		for k, f := range s.fields {
			c.fields[k] = f
		}
		return c
	}
	return v
}

func conforms(v any, t *typ) bool {
	switch v.(type) {
	case string:
		return t.k == tString
	case bool:
		return t.k == tBool
	case int:
		return t.k == tInt
	case *structVal:
		return t.k == tKindInfo
	case *sliceVal:
		return t.k == tSlice
	case *mapVal:
		return t.k == tMap
	case *closure:
		return t.k == tFunc
	case nilVal:
		return t.k == tSlice || t.k == tMap || t.k == tFunc
	}
	return false
}

// evalTyped evaluates x where a value of type t is expected, which gives an
// untyped composite literal its type.
func (p *pkg) evalTyped(e *env, x ast.Expr, t *typ) any {
	var v any
	if lit, ok := x.(*ast.CompositeLit); ok && lit.Type == nil {
		v = p.evalComposite(e, lit, t)
	} else {
		v = p.eval(e, x)
	}
	if !conforms(v, t) {
		p.fail(x, "value of %s does not have the expected type", types.ExprString(x))
	}
	if _, ok := v.(nilVal); ok {
		return zero(t)
	}
	return v
}

func (p *pkg) evalComposite(e *env, lit *ast.CompositeLit, t *typ) any {
	if lit.Type != nil {
		t = p.typeOf(e.file, lit.Type)
	}
	switch t.k {
	case tKindInfo:
		p.reached[lit.Pos()] = true
		p.reachedFiles[strings.SplitN(p.where(lit), ":", 2)[0]] = true
		s := &structVal{fields: map[string]any{}}
		for _, el := range lit.Elts {
			kv, ok := el.(*ast.KeyValueExpr)
			if !ok {
				p.fail(el, "KindInfo literal without field names")
			}
			id, ok := kv.Key.(*ast.Ident)
			if !ok {
				p.fail(kv.Key, "KindInfo field name is not an identifier")
			}
			if ft, ok := kindInfoFields[id.Name]; ok {
				s.fields[id.Name] = copyVal(p.evalTyped(e, kv.Value, ft))
			}
		}
		return s
	case tSlice:
		s := &sliceVal{t: t}
		for _, el := range lit.Elts {
			if _, ok := el.(*ast.KeyValueExpr); ok {
				p.fail(el, "indexed slice literal")
			}
			s.elems = append(s.elems, copyVal(p.evalTyped(e, el, t.elem)))
		}
		return s
	case tMap:
		m := &mapVal{t: t, m: map[any]any{}}
		for _, el := range lit.Elts {
			kv, ok := el.(*ast.KeyValueExpr)
			if !ok {
				p.fail(el, "map literal element without a key")
			}
			k := p.mapKey(kv.Key, p.evalTyped(e, kv.Key, t.key))
			if _, dup := m.m[k]; dup {
				p.fail(kv.Key, "duplicate map key %v", k)
			}
			m.m[k] = copyVal(p.evalTyped(e, kv.Value, t.elem))
		}
		return m
	}
	p.fail(lit, "unsupported composite literal")
	return nil
}

func (p *pkg) mapKey(n ast.Node, k any) any {
	switch k.(type) {
	case string, bool, int:
		return k
	}
	p.fail(n, "unsupported map key")
	return nil
}

func (p *pkg) eval(e *env, x ast.Expr) any {
	switch x := x.(type) {
	case *ast.ParenExpr:
		return p.eval(e, x.X)
	case *ast.BasicLit:
		switch x.Kind {
		case token.STRING:
			s, err := strconv.Unquote(x.Value)
			if err != nil {
				p.fail(x, "%v", err)
			}
			return s
		case token.INT:
			n, err := strconv.ParseInt(x.Value, 0, 64)
			if err != nil {
				p.fail(x, "%v", err)
			}
			return int(n)
		}
	case *ast.Ident:
		return p.evalIdent(e, x)
	case *ast.CompositeLit:
		if x.Type == nil {
			p.fail(x, "composite literal without a type")
		}
		return p.evalComposite(e, x, nil)
	case *ast.FuncLit:
		return &closure{ftype: x.Type, body: x.Body, env: e}
	case *ast.UnaryExpr:
		if x.Op == token.NOT {
			return !p.evalBool(e, x.X)
		}
	case *ast.BinaryExpr:
		return p.evalBinary(e, x)
	case *ast.SelectorExpr:
		if id, ok := x.X.(*ast.Ident); ok {
			if _, isImport := p.importName(e, id.Name); isImport {
				p.fail(x, "reference to %s from another package", types.ExprString(x))
			}
		}
		s, ok := p.eval(e, x.X).(*structVal)
		if !ok {
			p.fail(x, "selector %s on a value that is not a KindInfo", types.ExprString(x))
		}
		ft, ok := kindInfoFields[x.Sel.Name]
		if !ok {
			p.fail(x, "read of KindInfo field %s, which the table does not record", x.Sel.Name)
		}
		if v, ok := s.fields[x.Sel.Name]; ok {
			return v
		}
		return zero(ft)
	case *ast.IndexExpr:
		switch c := p.eval(e, x.X).(type) {
		case *mapVal:
			k := p.mapKey(x.Index, p.eval(e, x.Index))
			if v, ok := c.m[k]; ok {
				return copyVal(v)
			}
			return zero(c.t.elem)
		case *sliceVal:
			i := p.evalInt(e, x.Index)
			if i < 0 || i >= len(c.elems) {
				p.fail(x, "index %d out of range", i)
			}
			return copyVal(c.elems[i])
		}
	case *ast.CallExpr:
		return p.evalCall(e, x)
	}
	p.fail(x, "cannot evaluate %s statically", types.ExprString(x))
	return nil
}

func (p *pkg) evalBool(e *env, x ast.Expr) bool {
	b, ok := p.eval(e, x).(bool)
	if !ok {
		p.fail(x, "%s is not a bool", types.ExprString(x))
	}
	return b
}

func (p *pkg) evalInt(e *env, x ast.Expr) int {
	n, ok := p.eval(e, x).(int)
	if !ok {
		p.fail(x, "%s is not an int", types.ExprString(x))
	}
	return n
}

func (p *pkg) evalIdent(e *env, x *ast.Ident) any {
	if v, ok := e.lookup(x.Name); ok {
		return *v
	}
	if d, ok := p.consts[x.Name]; ok {
		if d.val == nil {
			p.fail(x, "constant %s has no value", x.Name)
		}
		ce := &env{vars: map[string]*any{}, file: d.file}
		ce.define("iota", d.iota)
		if d.typ != nil {
			return p.evalTyped(ce, d.val, p.typeOf(d.file, d.typ))
		}
		return p.eval(ce, d.val)
	}
	if _, ok := p.vars[x.Name]; ok {
		return p.packageVar(x)
	}
	if fd, ok := p.funcs[x.Name]; ok {
		return &closure{ftype: fd.Type, body: fd.Body, env: &env{vars: map[string]*any{}, file: p.fileOf(fd)}}
	}
	switch x.Name {
	case "true":
		return true
	case "false":
		return false
	case "nil":
		return nilVal{}
	}
	p.fail(x, "cannot resolve %s", x.Name)
	return nil
}

func (p *pkg) fileOf(n ast.Node) *ast.File {
	for _, f := range p.files {
		if f.Pos() <= n.Pos() && n.Pos() < f.End() {
			return f
		}
	}
	p.fail(n, "node outside the package files")
	return nil
}

// packageVar returns the value of the package-level variable x, evaluating its
// initializer once.
func (p *pkg) packageVar(x *ast.Ident) any {
	p.readVars[x.Name] = true
	if v, ok := p.varVals[x.Name]; ok {
		return v
	}
	if p.varBusy[x.Name] {
		p.fail(x, "initialization cycle through %s", x.Name)
	}
	p.varBusy[x.Name] = true
	defer delete(p.varBusy, x.Name)
	d := p.vars[x.Name]
	ve := &env{vars: map[string]*any{}, file: d.file}
	var v any
	switch {
	case d.val == nil && d.typ == nil:
		p.fail(d.pos, "variable %s has neither type nor value", x.Name)
	case d.val == nil:
		v = zero(p.typeOf(d.file, d.typ))
	case d.typ != nil:
		v = p.evalTyped(ve, d.val, p.typeOf(d.file, d.typ))
	default:
		v = p.eval(ve, d.val)
	}
	p.varVals[x.Name] = v
	return v
}

func (p *pkg) evalBinary(e *env, x *ast.BinaryExpr) any {
	switch x.Op {
	case token.LAND:
		return p.evalBool(e, x.X) && p.evalBool(e, x.Y)
	case token.LOR:
		return p.evalBool(e, x.X) || p.evalBool(e, x.Y)
	}
	l, r := p.eval(e, x.X), p.eval(e, x.Y)
	switch x.Op {
	case token.EQL, token.NEQ:
		switch l.(type) {
		case string, bool, int:
		default:
			p.fail(x, "comparison of non-basic values")
		}
		eq := l == r
		if x.Op == token.EQL {
			return eq
		}
		return !eq
	case token.ADD:
		switch lv := l.(type) {
		case string:
			if rv, ok := r.(string); ok {
				return lv + rv
			}
		case int:
			if rv, ok := r.(int); ok {
				return lv + rv
			}
		}
	}
	p.fail(x, "unsupported operator %s", x.Op)
	return nil
}

func (p *pkg) evalCall(e *env, x *ast.CallExpr) any {
	switch fn := x.Fun.(type) {
	case *ast.Ident:
		if _, local := e.lookup(fn.Name); !local && !p.inPackageScope(fn.Name) {
			if v, ok := p.builtin(e, x, fn.Name); ok {
				return v
			}
		}
	case *ast.SelectorExpr:
		if id, ok := fn.X.(*ast.Ident); ok {
			if path, isImport := p.importName(e, id.Name); isImport {
				if path == "maps" && fn.Sel.Name == "Copy" && len(x.Args) == 2 && !x.Ellipsis.IsValid() {
					dst := p.evalMap(e, x.Args[0])
					src := p.evalMap(e, x.Args[1])
					if dst.m == nil && len(src.m) > 0 {
						p.fail(x, "maps.Copy into a nil map")
					}
					for k, v := range src.m {
						dst.m[k] = copyVal(v)
					}
					return nilVal{}
				}
				p.fail(x, "call to %s from another package", types.ExprString(fn))
			}
		}
	}
	if x.Ellipsis.IsValid() {
		p.fail(x, "variadic call")
	}
	cl, ok := p.eval(e, x.Fun).(*closure)
	if !ok {
		p.fail(x, "call of %s, which is not a function of this package", types.ExprString(x.Fun))
	}
	args := make([]any, len(x.Args))
	for i, a := range x.Args {
		args[i] = copyVal(p.eval(e, a))
	}
	return p.invoke(x, cl, args)
}

func (p *pkg) evalMap(e *env, x ast.Expr) *mapVal {
	m, ok := p.eval(e, x).(*mapVal)
	if !ok {
		p.fail(x, "%s is not a map", types.ExprString(x))
	}
	return m
}

func (p *pkg) builtin(e *env, x *ast.CallExpr, name string) (any, bool) {
	switch name {
	case "make":
		if len(x.Args) == 0 {
			p.fail(x, "make without a type")
		}
		t := p.typeOf(e.file, x.Args[0])
		for _, a := range x.Args[1:] {
			p.evalInt(e, a)
		}
		switch t.k {
		case tMap:
			return &mapVal{t: t, m: map[any]any{}}, true
		case tSlice:
			s := &sliceVal{t: t}
			if len(x.Args) > 1 {
				for i := p.evalInt(e, x.Args[1]); i > 0; i-- {
					s.elems = append(s.elems, zero(t.elem))
				}
			}
			return s, true
		}
		p.fail(x, "make of an unsupported type")
	case "len":
		if len(x.Args) != 1 {
			p.fail(x, "len takes one argument")
		}
		switch v := p.eval(e, x.Args[0]).(type) {
		case string:
			return len(v), true
		case *sliceVal:
			return len(v.elems), true
		case *mapVal:
			return len(v.m), true
		}
		p.fail(x, "len of an unsupported value")
	case "append":
		if len(x.Args) == 0 {
			p.fail(x, "append without arguments")
		}
		s, ok := p.eval(e, x.Args[0]).(*sliceVal)
		if !ok {
			p.fail(x.Args[0], "append to a value that is not a slice")
		}
		out := &sliceVal{t: s.t, elems: append([]any(nil), s.elems...)}
		if x.Ellipsis.IsValid() {
			if len(x.Args) != 2 {
				p.fail(x, "append with ... takes two arguments")
			}
			more, ok := p.eval(e, x.Args[1]).(*sliceVal)
			if !ok {
				p.fail(x.Args[1], "spread of a value that is not a slice")
			}
			for _, v := range more.elems {
				out.elems = append(out.elems, copyVal(v))
			}
			return out, true
		}
		for _, a := range x.Args[1:] {
			out.elems = append(out.elems, copyVal(p.evalTyped(e, a, s.t.elem)))
		}
		return out, true
	case "delete":
		if len(x.Args) != 2 {
			p.fail(x, "delete takes two arguments")
		}
		m := p.evalMap(e, x.Args[0])
		delete(m.m, p.mapKey(x.Args[1], p.eval(e, x.Args[1])))
		return nilVal{}, true
	}
	return nil, false
}

// invoke runs a function of this package with the given arguments and returns
// its single result, or nilVal{} if it has none.
func (p *pkg) invoke(call ast.Node, cl *closure, args []any) any {
	p.depth++
	defer func() { p.depth-- }()
	if p.depth > 200 {
		p.fail(call, "call depth exceeds 200")
	}
	if cl.body == nil {
		p.fail(call, "call of a function without a body")
	}
	fe := cl.env.child()
	var names []*ast.Ident
	for _, field := range cl.ftype.Params.List {
		if _, ok := field.Type.(*ast.Ellipsis); ok {
			p.fail(field, "variadic function")
		}
		if len(field.Names) == 0 {
			names = append(names, ast.NewIdent("_"))
		}
		names = append(names, field.Names...)
	}
	if len(names) != len(args) {
		p.fail(call, "call with %d arguments to a function of %d parameters", len(args), len(names))
	}
	for i, n := range names {
		fe.define(n.Name, args[i])
	}
	if cl.ftype.Results != nil && cl.ftype.Results.NumFields() > 1 {
		p.fail(call, "function with several results")
	}
	if ret, v := p.execBlock(fe, cl.body.List); ret {
		return v
	}
	if cl.ftype.Results != nil && cl.ftype.Results.NumFields() > 0 {
		p.fail(call, "function returned without a value")
	}
	return nilVal{}
}

// execBlock runs stmts in a new scope of e and reports whether a return statement
// ended it, with the returned value.
func (p *pkg) execBlock(e *env, stmts []ast.Stmt) (bool, any) {
	scope := e.child()
	for _, s := range stmts {
		if ret, v := p.exec(scope, s); ret {
			return true, v
		}
	}
	return false, nil
}

func (p *pkg) exec(e *env, s ast.Stmt) (bool, any) {
	switch s := s.(type) {
	case *ast.EmptyStmt:
		return false, nil
	case *ast.BlockStmt:
		return p.execBlock(e, s.List)
	case *ast.ExprStmt:
		if _, ok := s.X.(*ast.CallExpr); ok {
			p.eval(e, s.X)
			return false, nil
		}
	case *ast.ReturnStmt:
		switch len(s.Results) {
		case 0:
			return true, nilVal{}
		case 1:
			return true, copyVal(p.eval(e, s.Results[0]))
		}
	case *ast.AssignStmt:
		p.assign(e, s)
		return false, nil
	case *ast.DeclStmt:
		p.declare(e, s)
		return false, nil
	case *ast.IfStmt:
		scope := e.child()
		if s.Init != nil {
			if ret, v := p.exec(scope, s.Init); ret {
				return true, v
			}
		}
		if p.evalBool(scope, s.Cond) {
			return p.execBlock(scope, s.Body.List)
		}
		if s.Else != nil {
			return p.exec(scope, s.Else)
		}
		return false, nil
	case *ast.RangeStmt:
		return p.execRange(e, s)
	}
	p.fail(s, "unsupported statement")
	return false, nil
}

func (p *pkg) assign(e *env, s *ast.AssignStmt) {
	if (s.Tok != token.DEFINE && s.Tok != token.ASSIGN) || len(s.Lhs) != len(s.Rhs) {
		p.fail(s, "unsupported assignment")
	}
	vals := make([]any, len(s.Rhs))
	skip := make([]bool, len(s.Lhs))
	for i, r := range s.Rhs {
		if sel, ok := s.Lhs[i].(*ast.SelectorExpr); ok && s.Tok == token.ASSIGN {
			if _, recorded := kindInfoFields[sel.Sel.Name]; !recorded {
				if _, ok := p.eval(e, sel.X).(*structVal); ok {
					skip[i] = true
					continue
				}
			}
		}
		vals[i] = copyVal(p.eval(e, r))
	}
	for i, l := range s.Lhs {
		if skip[i] {
			continue
		}
		if s.Tok == token.DEFINE {
			id, ok := l.(*ast.Ident)
			if !ok {
				p.fail(l, "short variable declaration of a non-identifier")
			}
			e.define(id.Name, vals[i])
			continue
		}
		p.store(e, l, vals[i])
	}
}

func (p *pkg) store(e *env, l ast.Expr, v any) {
	switch l := l.(type) {
	case *ast.Ident:
		if l.Name == "_" {
			return
		}
		if cell, ok := e.lookup(l.Name); ok {
			*cell = v
			return
		}
		p.fail(l, "assignment to %s, which is not a local variable", l.Name)
	case *ast.SelectorExpr:
		s, ok := p.eval(e, l.X).(*structVal)
		if !ok {
			p.fail(l, "field assignment on a value that is not a KindInfo")
		}
		ft := kindInfoFields[l.Sel.Name]
		if !conforms(v, ft) {
			p.fail(l, "value assigned to %s does not have the expected type", l.Sel.Name)
		}
		if _, ok := v.(nilVal); ok {
			v = zero(ft)
		}
		s.fields[l.Sel.Name] = v
		return
	case *ast.IndexExpr:
		switch c := p.eval(e, l.X).(type) {
		case *mapVal:
			if c.m == nil {
				p.fail(l, "assignment to an entry of a nil map")
			}
			c.m[p.mapKey(l.Index, p.eval(e, l.Index))] = v
			return
		case *sliceVal:
			i := p.evalInt(e, l.Index)
			if i < 0 || i >= len(c.elems) {
				p.fail(l, "index %d out of range", i)
			}
			c.elems[i] = v
			return
		}
	}
	p.fail(l, "unsupported assignment target")
}

func (p *pkg) declare(e *env, s *ast.DeclStmt) {
	g, ok := s.Decl.(*ast.GenDecl)
	if !ok || (g.Tok != token.VAR && g.Tok != token.CONST) {
		p.fail(s, "unsupported declaration")
	}
	for _, spec := range g.Specs {
		vs := spec.(*ast.ValueSpec)
		if len(vs.Values) != 0 && len(vs.Values) != len(vs.Names) {
			p.fail(vs, "unsupported declaration")
		}
		var t *typ
		if vs.Type != nil {
			t = p.typeOf(e.file, vs.Type)
		}
		for i, n := range vs.Names {
			switch {
			case len(vs.Values) == 0 && t == nil:
				p.fail(n, "declaration of %s without type or value", n.Name)
			case len(vs.Values) == 0:
				e.define(n.Name, zero(t))
			case t != nil:
				e.define(n.Name, copyVal(p.evalTyped(e, vs.Values[i], t)))
			default:
				e.define(n.Name, copyVal(p.eval(e, vs.Values[i])))
			}
		}
	}
}

func (p *pkg) execRange(e *env, s *ast.RangeStmt) (bool, any) {
	sv, ok := p.eval(e, s.X).(*sliceVal)
	if !ok {
		p.fail(s.X, "range over a value that is not a slice")
	}
	for i, v := range append([]any(nil), sv.elems...) {
		scope := e.child()
		vals := []any{i, copyVal(v)}
		for j, target := range []ast.Expr{s.Key, s.Value} {
			if target == nil {
				continue
			}
			if s.Tok == token.DEFINE {
				scope.define(target.(*ast.Ident).Name, vals[j])
			} else {
				p.store(scope, target, vals[j])
			}
		}
		if ret, v := p.execBlock(scope, s.Body.List); ret {
			return true, v
		}
	}
	return false, nil
}

// evalKinds evaluates the package's Kinds() method and returns its kinds by name.
func (p *pkg) evalKinds(receiver string) map[string]kindOut {
	var found []*ast.FuncDecl
	for _, m := range p.methods {
		if m.Name.Name != "Kinds" || m.Type.Params.NumFields() != 0 || m.Type.Results.NumFields() != 1 {
			continue
		}
		f := p.fileOf(m)
		t := p.tryTypeOf(f, m.Type.Results.List[0].Type)
		if t == nil || (t.k != tSlice && t.k != tMap) || t.elem.k != tKindInfo {
			continue
		}
		if receiver != "" && receiverType(m) != receiver {
			continue
		}
		found = append(found, m)
	}
	if len(found) != 1 {
		var where []string
		for _, m := range found {
			where = append(where, p.where(m)+" ("+receiverType(m)+")")
		}
		panic(evalError(fmt.Sprintf("%s: want exactly one Kinds() method returning KindInfo values, found %d %v; set receiver in sources.json", filepath.ToSlash(p.root), len(found), where)))
	}
	m := found[0]
	ke := &env{vars: map[string]*any{}, file: p.fileOf(m)}
	for _, n := range m.Recv.List[0].Names {
		ke.define(n.Name, receiverVal{})
	}
	result := p.invoke(m, &closure{ftype: m.Type, body: m.Body, env: ke}, nil)

	kinds := map[string]kindOut{}
	add := func(name string, v any) {
		s, ok := v.(*structVal)
		if !ok {
			p.fail(m, "Kinds() returned a value that is not a KindInfo")
		}
		if n, _ := s.fields["Name"].(string); n != "" && n != name {
			p.fail(m, "Kinds() maps key %q to a KindInfo named %q", name, n)
		}
		if name == "" {
			p.fail(m, "Kinds() returned a KindInfo without a name")
		}
		if _, dup := kinds[name]; dup {
			p.fail(m, "Kinds() returned kind %q twice", name)
		}
		kinds[name] = toKindOut(s)
	}
	switch r := result.(type) {
	case *sliceVal:
		for _, v := range r.elems {
			n, _ := v.(*structVal).fields["Name"].(string)
			add(n, v)
		}
	case *mapVal:
		for k, v := range r.m {
			add(k.(string), v)
		}
	default:
		p.fail(m, "Kinds() returned nil")
	}
	return kinds
}

func receiverType(m *ast.FuncDecl) string {
	t := m.Recv.List[0].Type
	if s, ok := t.(*ast.StarExpr); ok {
		t = s.X
	}
	return types.ExprString(t)
}

func toKindOut(s *structVal) kindOut {
	trueKeys := func(field string) []string {
		out := []string{}
		if m, ok := s.fields[field].(*mapVal); ok {
			for k, v := range m.m {
				if v == true {
					out = append(out, k.(string))
				}
			}
		}
		sort.Strings(out)
		return out
	}
	matchAttrs := []string{}
	if sl, ok := s.fields["MatchAttrs"].(*sliceVal); ok {
		for _, v := range sl.elems {
			matchAttrs = append(matchAttrs, v.(string))
		}
	}
	sort.Strings(matchAttrs)
	matchAny, _ := s.fields["MatchAny"].(bool)
	return kindOut{
		MatchAny:   matchAny,
		MatchAttrs: matchAttrs,
		NonEmpty:   trueKeys("NonEmptyAttrs"),
		Substitute: trueKeys("SubstituteAttrs"),
		Mergeable:  trueKeys("MergeableAttrs"),
		Resolve:    trueKeys("ResolveAttrs"),
	}
}

// checkAllReached fails on a KindInfo composite literal in the package that the
// evaluation of Kinds() did not reach. A literal counts when its own type is
// KindInfo or when it is an untyped element of a []KindInfo or map[...]KindInfo
// literal.
func (p *pkg) checkAllReached() {
	var missed []string
	for _, f := range p.files {
		check := func(lit *ast.CompositeLit) {
			if !p.reached[lit.Pos()] {
				missed = append(missed, p.where(lit))
			}
		}
		ast.Inspect(f, func(n ast.Node) bool {
			lit, ok := n.(*ast.CompositeLit)
			if !ok || lit.Type == nil {
				return true
			}
			t := p.tryTypeOf(f, lit.Type)
			switch {
			case t == nil:
			case t.k == tKindInfo:
				check(lit)
			case (t.k == tSlice || t.k == tMap) && t.elem.k == tKindInfo:
				for _, el := range lit.Elts {
					if kv, ok := el.(*ast.KeyValueExpr); ok {
						el = kv.Value
					}
					if u, ok := el.(*ast.UnaryExpr); ok && u.Op == token.AND {
						el = u.X
					}
					if c, ok := el.(*ast.CompositeLit); ok && c.Type == nil {
						check(c)
					}
				}
			}
			return true
		})
	}
	if len(missed) > 0 {
		sort.Strings(missed)
		panic(evalError(fmt.Sprintf("KindInfo literals not returned by Kinds(): %s", strings.Join(missed, ", "))))
	}
}

// checkReadVarsUnmutated fails if any function of the package assigns to, deletes
// from or copies into a package-level variable that Kinds() read.
func (p *pkg) checkReadVarsUnmutated() {
	root := func(x ast.Expr) string {
		for {
			switch y := x.(type) {
			case *ast.Ident:
				return y.Name
			case *ast.IndexExpr:
				x = y.X
			case *ast.SelectorExpr:
				x = y.X
			case *ast.ParenExpr:
				x = y.X
			case *ast.StarExpr:
				x = y.X
			default:
				return ""
			}
		}
	}
	for _, f := range p.files {
		for _, d := range f.Decls {
			fd, ok := d.(*ast.FuncDecl)
			if !ok || fd.Body == nil {
				continue
			}
			ast.Inspect(fd.Body, func(n ast.Node) bool {
				var targets []ast.Expr
				switch n := n.(type) {
				case *ast.AssignStmt:
					if n.Tok != token.DEFINE {
						targets = n.Lhs
					}
				case *ast.IncDecStmt:
					targets = []ast.Expr{n.X}
				case *ast.CallExpr:
					if len(n.Args) > 0 {
						switch fn := n.Fun.(type) {
						case *ast.Ident:
							if fn.Name == "delete" || fn.Name == "clear" {
								targets = n.Args[:1]
							}
						case *ast.SelectorExpr:
							if fn.Sel.Name == "Copy" || fn.Sel.Name == "DeleteFunc" {
								targets = n.Args[:1]
							}
						}
					}
				}
				for _, t := range targets {
					if name := root(t); p.readVars[name] {
						p.fail(t, "package-level variable %s, which Kinds() reads, is modified here", name)
					}
				}
				return true
			})
		}
	}
}

func sortedKeys[V any](m map[string]V) []string {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}

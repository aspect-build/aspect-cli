// Command buildfmt prints the bytes that buildtools' build.Format produces for
// Starlark files. It is the oracle for the bazel-starlark crate: the formatter
// corpus goldens are settled with it (orion/parity/buildfile/sets.py).
//
// It builds against each buildtools commit synced in
// crates/starlark-cst/tools/buildtools.json: go.mod pins 2eb4fccefb52 (the
// Gazelle v2 reference) and go.<commit>.mod each other commit. Select one with
// `go build -modfile=FILE`. The sources import the buildtools module as
// github.com/bazelbuild/buildtools; a commit whose module path differs builds
// from a copy with the import path rewritten (orion/parity/buildfile/sets.py).
//
// The parser is chosen from the file name by build.Parse of the linked commit
// (BUILD, WORKSPACE, MODULE.bazel, .bzl, otherwise default Starlark; later
// commits add REPO.bazel, VENDOR.bazel and *.build.bazel).
//
// Usage:
//
//	buildfmt [-name NAME] FILE
//	    Format FILE and write the result to stdout. NAME, if given, replaces
//	    FILE as the name that picks the parser and that build.Parse records
//	    as the file's path.
//
//	buildfmt -batch
//	    Read lines of the form NAME<TAB>INPUT<TAB>OUTPUT from stdin and write
//	    the formatted INPUT to OUTPUT for each, with NAME as above. A file
//	    that does not parse gets no OUTPUT; its error goes to stderr and the
//	    exit code is 1 once all lines are processed.
//
//	buildfmt -classify
//	    Read file names from stdin, one per line, and print NAME<TAB>TYPE for
//	    each, TYPE being the value of the build.FileType build.Parse picks.
//
//	buildfmt -facts DIR
//	    Print the profile facts of the buildtools source in DIR, the linked
//	    module's root, as JSON (see facts.go).
package main

import (
	"bufio"
	"flag"
	"fmt"
	"os"
	"strings"

	"github.com/bazelbuild/buildtools/build"
)

func format(name, input string) ([]byte, error) {
	data, err := os.ReadFile(input)
	if err != nil {
		return nil, err
	}
	f, err := build.Parse(name, data)
	if err != nil {
		return nil, err
	}
	return build.Format(f), nil
}

func main() {
	name := flag.String("name", "", "file name that selects the parser (defaults to FILE)")
	batch := flag.Bool("batch", false, "read NAME<TAB>INPUT<TAB>OUTPUT lines from stdin")
	classify := flag.Bool("classify", false, "print the file type of each name on stdin")
	factsDir := flag.String("facts", "", "print the profile facts of the buildtools source in this directory")
	flag.Parse()

	if *factsDir != "" {
		printFacts(*factsDir)
		return
	}
	if *classify {
		scanner := bufio.NewScanner(os.Stdin)
		for scanner.Scan() {
			f, err := build.Parse(scanner.Text(), nil)
			if err != nil {
				fmt.Fprintf(os.Stderr, "buildfmt: %v\n", err)
				os.Exit(1)
			}
			fmt.Printf("%s\t%d\n", scanner.Text(), int(f.Type))
		}
		return
	}

	if *batch {
		failed := false
		scanner := bufio.NewScanner(os.Stdin)
		scanner.Buffer(make([]byte, 1<<20), 1<<20)
		for scanner.Scan() {
			line := scanner.Text()
			if line == "" {
				continue
			}
			parts := strings.Split(line, "\t")
			if len(parts) != 3 {
				fmt.Fprintf(os.Stderr, "buildfmt: malformed batch line %q\n", line)
				os.Exit(2)
			}
			out, err := format(parts[0], parts[1])
			if err != nil {
				fmt.Fprintf(os.Stderr, "buildfmt: %s: %v\n", parts[1], err)
				failed = true
				continue
			}
			if err := os.WriteFile(parts[2], out, 0o644); err != nil {
				fmt.Fprintf(os.Stderr, "buildfmt: %v\n", err)
				os.Exit(2)
			}
		}
		if err := scanner.Err(); err != nil {
			fmt.Fprintf(os.Stderr, "buildfmt: %v\n", err)
			os.Exit(2)
		}
		if failed {
			os.Exit(1)
		}
		return
	}

	if flag.NArg() != 1 {
		fmt.Fprintln(os.Stderr, "usage: buildfmt [-name NAME] FILE | buildfmt -batch | buildfmt -classify | buildfmt -facts DIR")
		os.Exit(2)
	}
	input := flag.Arg(0)
	if *name == "" {
		*name = input
	}
	out, err := format(*name, input)
	if err != nil {
		fmt.Fprintf(os.Stderr, "buildfmt: %v\n", err)
		os.Exit(1)
	}
	os.Stdout.Write(out)
}

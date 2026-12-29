// Adds a module version to the proxy: mkproxy DIR PATH VERSION TIME [SUBDIR...]
// Each SUBDIR is a package besides the one at the root. What go.mod requires
// comes on standard input, and the package at the root imports those modules,
// unless NO_IMPORTS is set. A TIME of "none" gives the version no date. With
// NO_GO_MOD set, the module itself has no go.mod.
package main

import (
	"archive/zip"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
)

func check(err error) {
	if err != nil {
		panic(err)
	}
}

func main() {
	dir, path, version, date := os.Args[1], os.Args[2], os.Args[3], os.Args[4]
	rest, err := io.ReadAll(os.Stdin)
	check(err)
	mod := fmt.Sprintf("module %s\n\n%s", path, rest)
	dir = filepath.Join(dir, path, "@v")
	check(os.MkdirAll(dir, 0o755))
	info := fmt.Sprintf(`{"Version":%q,"Time":%q}`, version, date)
	if date == "none" {
		info = fmt.Sprintf(`{"Version":%q}`, version)
	}
	check(os.WriteFile(filepath.Join(dir, version+".info"), []byte(info), 0o644))
	check(os.WriteFile(filepath.Join(dir, version+".mod"), []byte(mod), 0o644))
	list, err := os.OpenFile(filepath.Join(dir, "list"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644)
	check(err)
	fmt.Fprintln(list, version)
	check(list.Close())
	out, err := os.Create(filepath.Join(dir, version+".zip"))
	check(err)
	archive := zip.NewWriter(out)
	add := func(name, text string) {
		file, err := archive.Create(path + "@" + version + "/" + name)
		check(err)
		_, err = io.WriteString(file, text)
		check(err)
	}
	// The proxy makes up a go.mod for a module without one.
	if os.Getenv("NO_GO_MOD") == "" {
		add("go.mod", mod)
	}
	imports := ""
	for _, line := range strings.Split(string(rest), "\n") {
		if fields := strings.Fields(line); len(fields) == 3 && fields[0] == "require" && os.Getenv("NO_IMPORTS") == "" {
			imports += fmt.Sprintf("import _ %q\n", fields[1])
		}
	}
	add("lib.go", "package lib\n\n"+imports+"\nconst Version = \""+version+"\"\n")
	for _, sub := range os.Args[5:] {
		add(sub+"/sub.go", "package sub\n")
	}
	check(archive.Close())
	check(out.Close())
}

package facts

import (
	"slices"
	"strings"

	"github.com/rafael-aba/code-visualizer/server/internal/ir"
)

// Site is a place a function is called from.
type Site struct {
	// Fn is the function the call is in, or -1.
	Fn int
	// Arg is the text of what is passed for a parameter, or "" if unknown.
	Arg func(i int, name string) string
}

// FollowAddresses works out the address of HTTP requests that a function gets
// as a parameter, from what its callers pass. sites lists the calls to a
// function.
func FollowAddresses(functions []*ir.Function, sites func(fn int) []Site) {
	// addresses lists what an address in a function can stand for.
	var addresses func(fn int, address string, depth int) []string
	addresses = func(fn int, address string, depth int) []string {
		name, rest, ok := strings.Cut(strings.TrimPrefix(address, "{"), "}")
		if !ok || fn < 0 || depth > 4 || !strings.HasPrefix(address, "{") {
			return []string{address}
		}
		i := slices.IndexFunc(functions[fn].Params, func(p ir.Param) bool { return p.Name == name })
		if i < 0 {
			return []string{address}
		}
		var out []string
		add := func(s string) {
			if !slices.Contains(out, s) {
				out = append(out, s)
			}
		}
		for _, s := range sites(fn) {
			if s.Fn == fn {
				continue
			}
			if arg := s.Arg(i, name); arg == "" {
				add(address)
			} else {
				for _, a := range addresses(s.Fn, arg, depth+1) {
					add(a + rest)
				}
			}
		}
		if len(out) == 0 {
			return []string{address}
		}
		return out
	}
	for fn, f := range functions {
		var out []ir.HTTPCall
		for _, h := range f.HTTP {
			for _, a := range addresses(fn, h.URL, 0) {
				found := h
				// Another unknown address is no better.
				if found.URL = a; found.Host() == "" {
					found = h
				}
				if !slices.Contains(out, found) {
					out = append(out, found)
				}
			}
		}
		f.HTTP = out
	}
}

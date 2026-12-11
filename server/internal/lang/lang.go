// Package lang reads the code of a project, whatever it is written in.
package lang

import (
	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	"github.com/rafael-aba/code-visualizer/server/internal/lang/csharp"
	"github.com/rafael-aba/code-visualizer/server/internal/lang/golang"
	"github.com/rafael-aba/code-visualizer/server/internal/lang/python"
	"github.com/rafael-aba/code-visualizer/server/internal/lang/rust"
	"github.com/rafael-aba/code-visualizer/server/internal/project"
)

// Analyze reads a project.
func Analyze(p *project.Project) *ir.Program {
	out := ir.NewProgram()
	python.Analyze(p, out)
	golang.Analyze(p, out)
	csharp.Analyze(p, out)
	rust.Analyze(p, out)
	return out
}

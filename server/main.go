// Code Visualizer charts the REST APIs of a GitHub repository.
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"sync"
	"syscall"
	"time"

	"github.com/rafael-aba/code-visualizer/server/internal/graph"
	"github.com/rafael-aba/code-visualizer/server/internal/ir"
	"github.com/rafael-aba/code-visualizer/server/internal/lang"
	"github.com/rafael-aba/code-visualizer/server/internal/project"
	"github.com/rafael-aba/code-visualizer/server/internal/source"
)

// job is one analysis, as handed to the process that does it.
type job struct {
	Dir  string
	Name string
	// Before is, for a pull request, the code before it.
	Before *source.Before
}

func analyze(j job) *graph.Graph {
	read := func(dir string) (*project.Project, *ir.Program) {
		p := project.Load(dir, j.Name)
		return p, lang.Analyze(p)
	}
	p, after := read(j.Dir)
	if j.Before == nil {
		return graph.Build(after)
	}
	_, before := read(j.Before.Dir)
	before.MoveFiles(j.Before.Renames, p.ServiceOf)
	return graph.Diff(before, after)
}

func writeJSON(w io.Writer, v any, indent string) error {
	e := json.NewEncoder(w)
	e.SetEscapeHTML(false)
	e.SetIndent("", indent)
	return e.Encode(v)
}

// analyzeApart analyzes in a process of its own. The code being read is
// anybody's, and whatever it trips over should not take the server down with
// it.
func analyzeApart(ctx context.Context, j job) (json.RawMessage, error) {
	self, err := os.Executable()
	if err != nil {
		return nil, err
	}
	// Not as an argument: a pull request can move thousands of files.
	in, err := json.Marshal(j)
	if err != nil {
		return nil, err
	}
	var out, errs bytes.Buffer
	cmd := exec.CommandContext(ctx, self, "job")
	cmd.Stdin, cmd.Stdout, cmd.Stderr = bytes.NewReader(in), &out, &errs
	if err := cmd.Run(); err != nil {
		if s, ok := cmd.ProcessState.Sys().(syscall.WaitStatus); ok && s.Signaled() && s.Signal() == syscall.SIGKILL {
			return nil, errors.New("This repository needs more memory than the app is allowed to use.")
		}
		log.Printf("analysis failed: %v\n%.4000s", err, errs.String())
		return nil, errors.New("The analysis crashed on this repository.")
	}
	return bytes.TrimSpace(out.Bytes()), nil
}

func run(ctx context.Context, url string, stage func(string)) ([]byte, error) {
	link, err := source.Parse(url)
	if err != nil {
		return nil, err
	}
	tmp, err := os.MkdirTemp("", "chart-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(tmp)
	stage("download")
	got, err := source.Fetch(ctx, link, tmp)
	if err != nil {
		return nil, err
	}
	stage("analyze")
	chart, err := analyzeApart(ctx, job{Dir: got.Dir, Name: link.Repo, Before: got.Before})
	if err != nil {
		return nil, err
	}
	var out bytes.Buffer
	err = writeJSON(&out, struct {
		Repo  source.Checkout `json:"repo"`
		Graph json.RawMessage `json:"graph"`
	}{got.Checkout, chart}, "")
	return bytes.TrimSpace(out.Bytes()), err
}

// running counts the analyses under way.
var running sync.WaitGroup

// handleAnalyze charts the repository in ?url=, as a stream of events: the
// stages it goes through, then `done` or `failed`.
func handleAnalyze(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Content-Type", "text/event-stream")
	w.Header().Set("Cache-Control", "no-cache")
	// nginx would hold back the progress messages.
	w.Header().Set("X-Accel-Buffering", "no")
	flush := http.NewResponseController(w)

	type event struct {
		name string
		data []byte
	}
	// The browser going away stops the work, git processes included.
	ctx := r.Context()
	events := make(chan event)
	send := func(name string, data []byte) {
		select {
		case events <- event{name, data}:
		case <-ctx.Done():
		}
	}
	running.Go(func() {
		defer close(events)
		out, err := run(ctx, r.URL.Query().Get("url"), func(s string) { send("stage", []byte(s)) })
		if err != nil {
			send("failed", bytes.ReplaceAll([]byte(err.Error()), []byte("\n"), []byte(" ")))
			return
		}
		send("done", out)
	})
	alive := time.NewTicker(15 * time.Second)
	defer alive.Stop()
	for {
		select {
		case e, ok := <-events:
			if !ok {
				return
			}
			fmt.Fprintf(w, "event: %s\ndata: %s\n\n", e.name, e.data)
		case <-alive.C:
			io.WriteString(w, ":\n\n")
		}
		flush.Flush()
	}
}

// page serves the web page's files, and the page itself for anything else.
func page(dir string) http.HandlerFunc {
	root := http.Dir(dir)
	return func(w http.ResponseWriter, r *http.Request) {
		// After an update, browsers must not run the old page.
		w.Header().Set("Cache-Control", "no-cache")
		if f, err := root.Open(r.URL.Path); err == nil {
			defer f.Close()
			if info, err := f.Stat(); err == nil && info.Mode().IsRegular() {
				http.ServeContent(w, r, info.Name(), info.ModTime(), f)
				return
			}
		}
		http.ServeFile(w, r, filepath.Join(dir, "index.html"))
	}
}

func env(name, fallback string) string {
	if v := os.Getenv(name); v != "" {
		return v
	}
	return fallback
}

func serve() error {
	port := env("PORT", "33333")
	mux := http.NewServeMux()
	mux.HandleFunc("GET /api/health", func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		io.WriteString(w, `"ok"`)
	})
	mux.HandleFunc("GET /api/analyze", handleAnalyze)
	mux.HandleFunc("GET /", page(env("STATIC_DIR", "static")))

	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGTERM, syscall.SIGINT)
	defer stop()
	s := &http.Server{Addr: ":" + port, Handler: mux, ReadHeaderTimeout: 10 * time.Second}
	go func() {
		<-ctx.Done()
		s.Close()
	}()
	fmt.Println("Code Visualizer listening on port", port)
	if err := s.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		return err
	}
	// Closing connections stops the work behind them. Give it a moment to
	// delete half-done downloads.
	done := make(chan struct{})
	go func() {
		running.Wait()
		close(done)
	}()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
	}
	return nil
}

func main() {
	if err := command(os.Args[1:]); err != nil {
		fmt.Fprintln(os.Stderr, "Error:", err)
		os.Exit(1)
	}
}

func command(args []string) error {
	if len(args) == 0 {
		return serve()
	}
	switch args[0] {
	case "job":
		// How the server runs an analysis; see analyzeApart.
		// Out of memory: Linux should stop this process, not the server.
		_ = os.WriteFile("/proc/self/oom_score_adj", []byte("1000"), 0)
		var j job
		if err := json.NewDecoder(os.Stdin).Decode(&j); err != nil {
			return err
		}
		return writeJSON(os.Stdout, analyze(j), "")
	case "analyze":
		// `analyze <dir> [<dir before>]`, for trying things out.
		if len(args) < 2 {
			return errors.New("usage: analyze <dir> [<dir before>]")
		}
		j := job{Dir: args[1], Name: filepath.Base(args[1])}
		if len(args) > 2 {
			j.Before = &source.Before{Dir: args[2]}
		}
		return writeJSON(os.Stdout, analyze(j), "  ")
	case "health":
		// For the image's health check.
		r, err := http.Get("http://127.0.0.1:" + env("PORT", "33333") + "/api/health")
		if err != nil {
			return err
		}
		r.Body.Close()
		if r.StatusCode != http.StatusOK {
			return errors.New(r.Status)
		}
		return nil
	}
	return fmt.Errorf("unknown command %q", args[0])
}

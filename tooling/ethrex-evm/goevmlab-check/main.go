// Command goevmlab-check runs state-test fixtures through geth's `evm statetest`
// and `ethrex-evm statetest` and compares them with goevmlab's own drivers and
// comparison: the EIP-3155 traces after goevmlab's normalisation must be equal
// line by line, and the state roots must agree with and without tracing.
//
// ethrex-evm is driven by goevmlab's geth drivers (one process per test, and
// batch mode over stdin), since its command line and output follow geth's.
// The batch driver keeps one child per mode, so traces and untraced roots
// each get their own batch child. Every run is bounded by --timeout: a client
// that never prints a state root would otherwise leave a batch read waiting.
//
// A fixture file usually holds many tests, each with several post entries.
// geth runs tests in Go's random map order, and goevmlab's drivers stop at the
// first state root, so every (test, fork, index) is first written out to a
// file of its own. --per-file keeps only the first N of them per fixture, in
// test-name and fork order.
//
// Usage:
//
//	goevmlab-check --geth <evm> --ethrex <ethrex-evm> [--per-file N] <fixture.json>...
//
// The `pass` verdicts the two clients print on stdout (their post-state and
// logs checks) must agree too: a logs-hash regression leaves traces and roots
// equal but fails the fixture.
//
// It exits 1 when any test differs, printing the first differing lines, and 2
// when the fixtures hold no test at all.
package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/holiman/goevmlab/evms"
)

func main() {
	os.Exit(run())
}

func run() int {
	gethPath := flag.String("geth", "", "path to geth's evm binary")
	ethrexPath := flag.String("ethrex", "", "path to the ethrex-evm binary")
	perFile := flag.Int("per-file", 0, "run only the first N subtests of each fixture (0: all)")
	timeout := flag.Duration("timeout", time.Minute, "longest one client may take on one test")
	flag.Parse()
	if *gethPath == "" || *ethrexPath == "" || flag.NArg() == 0 {
		fmt.Fprintln(os.Stderr, "usage: goevmlab-check --geth <evm> --ethrex <ethrex-evm> [--per-file N] <fixture.json>...")
		return 2
	}
	tracers := []evms.Evm{
		evms.NewGethEVM(*gethPath, "geth"),
		evms.NewGethEVM(*ethrexPath, "ethrex"),
		evms.NewGethBatchVM(*ethrexPath, "ethrex-batch"),
	}
	// A batch child runs in the mode of its first test, traced or not, so the
	// untraced roots come from a batch child of their own.
	rooters := []evms.Evm{tracers[0], tracers[1], evms.NewGethBatchVM(*ethrexPath, "ethrex-batch-roots")}
	defer func() {
		for _, vm := range []evms.Evm{tracers[0], tracers[1], tracers[2], rooters[2]} {
			vm.Close()
		}
	}()
	dir, err := os.MkdirTemp("", "goevmlab-check")
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		return 2
	}
	defer os.RemoveAll(dir)

	failed, total := 0, 0
	for _, fixture := range flag.Args() {
		tests, err := split(fixture, dir, *perFile)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			return 2
		}
		if len(tests) == 0 {
			fmt.Fprintf(os.Stderr, "%s holds no test: nothing to compare\n", fixture)
			return 2
		}
		for _, test := range tests {
			total++
			err := check(tracers, rooters, test.file, *timeout)
			if err == nil {
				err = checkVerdicts(map[string]string{"geth": *gethPath, "ethrex": *ethrexPath}, test.file, *timeout)
			}
			if err != nil {
				failed++
				var stalled stalledError
				if errors.As(err, &stalled) {
					// The stalled child can't take another test, and
					// closing it would wait on it: kill the clients
					// and stop here.
					fmt.Printf("FAIL %s %s\n%v\n", fixture, test.name, err)
					killDescendants()
					os.Exit(1)
				}
				fmt.Printf("FAIL %s %s\n%v\n", fixture, test.name, err)
				continue
			}
			fmt.Printf("ok   %s %s\n", fixture, test.name)
		}
	}
	if total == 0 {
		fmt.Fprintln(os.Stderr, "the fixtures hold no test: nothing was compared")
		return 2
	}
	fmt.Printf("%d of %d tests differ\n", failed, total)
	if failed > 0 {
		return 1
	}
	return 0
}

type splitTest struct {
	name string
	file string
}

// split writes each subtest of a fixture file (the first n, if n > 0) to a
// file of its own under dir.
func split(fixture, dir string, n int) ([]splitTest, error) {
	data, err := os.ReadFile(fixture)
	if err != nil {
		return nil, err
	}
	var tests map[string]json.RawMessage
	if err := json.Unmarshal(data, &tests); err != nil {
		return nil, fmt.Errorf("%s: %v", fixture, err)
	}
	names := make([]string, 0, len(tests))
	for name := range tests {
		names = append(names, name)
	}
	slices.Sort(names)
	var out []splitTest
	for _, name := range names {
		var test map[string]json.RawMessage
		if err := json.Unmarshal(tests[name], &test); err != nil {
			return nil, fmt.Errorf("%s: %s: %v", fixture, name, err)
		}
		var post map[string][]json.RawMessage
		if err := json.Unmarshal(test["post"], &post); err != nil {
			return nil, fmt.Errorf("%s: %s: post: %v", fixture, name, err)
		}
		forks := make([]string, 0, len(post))
		for fork := range post {
			forks = append(forks, fork)
		}
		slices.Sort(forks)
		for _, fork := range forks {
			for i, entry := range post[fork] {
				if n > 0 && len(out) == n {
					return out, nil
				}
				file, err := writeSubtest(dir, fixture, name, test, fork, entry)
				if err != nil {
					return nil, err
				}
				out = append(out, splitTest{name: fmt.Sprintf("%s %s[%d]", name, fork, i), file: file})
			}
		}
	}
	return out, nil
}

// writeSubtest writes test `name` with only one post entry, `fork`'s `entry`.
func writeSubtest(dir, fixture, name string, test map[string]json.RawMessage, fork string, entry json.RawMessage) (string, error) {
	single := make(map[string]json.RawMessage, len(test))
	for k, v := range test {
		single[k] = v
	}
	post, err := json.Marshal(map[string][]json.RawMessage{fork: {entry}})
	if err != nil {
		return "", err
	}
	single["post"] = post
	data, err := json.Marshal(map[string]any{name: single})
	if err != nil {
		return "", err
	}
	f, err := os.CreateTemp(dir, strings.TrimSuffix(filepath.Base(fixture), ".json")+"-*.json")
	if err != nil {
		return "", err
	}
	_, err = f.Write(data)
	if cerr := f.Close(); err == nil {
		err = cerr
	}
	return f.Name(), err
}

// stalledError reports a client that did not finish a test in time.
type stalledError struct{ msg string }

func (e stalledError) Error() string { return e.msg }

// bounded runs f, giving up after timeout.
func bounded(name string, timeout time.Duration, f func() error) error {
	done := make(chan error, 1)
	go func() { done <- f() }()
	select {
	case err := <-done:
		return err
	case <-time.After(timeout):
		return stalledError{fmt.Sprintf("%s did not finish within %v (no state root?)", name, timeout)}
	}
}

// killDescendants kills every process this one started, directly or not, so a
// stalled client does not outlive the check. goevmlab's drivers own their
// exec.Cmd values, so the processes are found through /proc (Linux).
func killDescendants() {
	entries, err := os.ReadDir("/proc")
	if err != nil {
		fmt.Fprintf(os.Stderr, "cannot list processes to kill: %v\n", err)
		return
	}
	children := make(map[int][]int)
	for _, entry := range entries {
		pid, err := strconv.Atoi(entry.Name())
		if err != nil {
			continue
		}
		stat, err := os.ReadFile(filepath.Join("/proc", entry.Name(), "stat"))
		if err != nil {
			continue
		}
		// The command name, in parentheses, may hold spaces: the parent
		// pid is the second field after its closing parenthesis.
		fields := strings.Fields(string(stat[bytes.LastIndexByte(stat, ')')+1:]))
		if len(fields) < 2 {
			continue
		}
		if ppid, err := strconv.Atoi(fields[1]); err == nil {
			children[ppid] = append(children[ppid], pid)
		}
	}
	queue := []int{os.Getpid()}
	for len(queue) > 0 {
		pid := queue[0]
		queue = queue[1:]
		for _, child := range children[pid] {
			_ = syscall.Kill(child, syscall.SIGKILL)
			queue = append(queue, child)
		}
	}
}

// check compares the traces of one test file across tracers, and its
// untraced state roots across rooters.
func check(tracers, rooters []evms.Evm, file string, timeout time.Duration) error {
	var readers []io.Reader
	for _, vm := range tracers {
		out := new(bytes.Buffer)
		err := bounded(vm.Name(), timeout, func() error {
			res, err := vm.RunStateTest(file, out, false)
			if err != nil {
				return fmt.Errorf("%s failed: %v (%s)", vm.Name(), err, res.Cmd)
			}
			return nil
		})
		if err != nil {
			return err
		}
		// goevmlab writes `{"stateRoot":""}` when a client printed no root.
		if strings.Contains(out.String(), `{"stateRoot":""}`) {
			return fmt.Errorf("%s printed no state root", vm.Name())
		}
		readers = append(readers, out)
	}
	if equal, _, diff := evms.CompareFiles(tracers, readers); !equal {
		return fmt.Errorf("traces differ:\n%s", diff)
	}
	roots := make([]string, len(rooters))
	for i, vm := range rooters {
		err := bounded(vm.Name(), timeout, func() error {
			root, cmd, err := vm.GetStateRoot(file)
			if err != nil {
				return fmt.Errorf("%s: no state root: %v (%s)", vm.Name(), err, cmd)
			}
			if root == "" {
				return fmt.Errorf("%s printed no untraced state root (%s)", vm.Name(), cmd)
			}
			roots[i] = root
			return nil
		})
		if err != nil {
			return err
		}
	}
	for i, root := range roots {
		if root != roots[0] {
			return fmt.Errorf("untraced state roots differ: %s has %s, %s has %s",
				rooters[0].Name(), roots[0], rooters[i].Name(), root)
		}
	}
	return nil
}

// checkVerdicts runs `<bin> statetest <file>` for each client and requires
// their stdout reports to agree, test by test, on `pass`.
func checkVerdicts(bins map[string]string, file string, timeout time.Duration) error {
	type result struct {
		Name  string `json:"name"`
		Fork  string `json:"fork"`
		Pass  *bool  `json:"pass"`
		Error string `json:"error"`
	}
	verdicts := make(map[string]map[string]result, len(bins))
	for name, bin := range bins {
		var stdout bytes.Buffer
		err := bounded(name, timeout, func() error {
			cmd := exec.Command(bin, "statetest", file)
			cmd.Stdout = &stdout
			// A failing fixture is reported on stdout, not by the exit status.
			_ = cmd.Run()
			return nil
		})
		if err != nil {
			return err
		}
		var results []result
		if err := json.Unmarshal(stdout.Bytes(), &results); err != nil {
			return fmt.Errorf("%s statetest printed no result list: %v", name, err)
		}
		// Each split file holds one subtest: exactly one verdict, given explicitly.
		if len(results) != 1 {
			return fmt.Errorf("%s statetest reported %d results, want 1", name, len(results))
		}
		if results[0].Pass == nil {
			return fmt.Errorf("%s statetest reported no pass verdict", name)
		}
		byTest := map[string]result{results[0].Name + " " + results[0].Fork: results[0]}
		verdicts[name] = byTest
	}
	geth, ethrex := verdicts["geth"], verdicts["ethrex"]
	if len(geth) != len(ethrex) {
		return fmt.Errorf("geth reported %d results, ethrex %d", len(geth), len(ethrex))
	}
	for key, g := range geth {
		e, ok := ethrex[key]
		if !ok {
			return fmt.Errorf("ethrex reported no result for %s", key)
		}
		if *g.Pass != *e.Pass {
			return fmt.Errorf("%s: geth pass=%v (%s), ethrex pass=%v (%s)", key, *g.Pass, g.Error, *e.Pass, e.Error)
		}
	}
	return nil
}

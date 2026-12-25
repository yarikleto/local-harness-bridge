package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"os"
	"os/exec"
	"syscall"
	"time"
)

// cleanupTime is how long hbridge may take to stop an agent and remove its container.
const cleanupTime = 120 * time.Second

// Spec is a request to run an agent. docs/PROTOCOL.md lists every field.
type Spec struct {
	Harness    string  `json:"harness"`
	Prompt     string  `json:"prompt"`
	Resume     string  `json:"resume,omitempty"`
	Cwd        string  `json:"cwd"`
	Permission string  `json:"permission"`
	Sandbox    Sandbox `json:"sandbox"`
	TimeoutMs  int64   `json:"timeoutMs"`
	Label      string  `json:"label"`
}

type Sandbox struct {
	Kind string `json:"kind"`
	Home string `json:"home"`
}

// Event is one step of a run. The last event has the type "done" and the result.
type Event struct {
	Type   string  `json:"type"`
	Text   string  `json:"text"`
	Result *Result `json:"result"`
}

type Result struct {
	OK        bool   `json:"ok"`
	SessionID string `json:"sessionId"`
	Error     *struct {
		Kind    string `json:"kind"`
		Message string `json:"message"`
	} `json:"error"`
}

// RunAgent runs an agent, passes its events to handle, and returns the result. Cancelling ctx, or an error from
// handle, stops the agent.
func RunAgent(ctx context.Context, spec Spec, handle func(Event) error) (*Result, error) {
	ctx, stop := context.WithCancel(ctx)
	defer stop()
	request, err := json.Marshal(spec)
	if err != nil {
		return nil, err
	}

	hbridge := exec.CommandContext(ctx, executable(), "run", "-f", "jsonl", "--spec", "-")
	hbridge.Stdin = bytes.NewReader(request)
	hbridge.Stderr = os.Stderr
	// SIGTERM lets hbridge stop the agent and remove its container. SIGKILL, the default, would not.
	hbridge.Cancel = func() error { return hbridge.Process.Signal(syscall.SIGTERM) }
	hbridge.WaitDelay = cleanupTime
	output, err := hbridge.StdoutPipe()
	if err != nil {
		return nil, err
	}
	if err := hbridge.Start(); err != nil {
		return nil, err
	}

	result, problem := readEvents(output, handle)
	if problem != nil {
		stop()
	}
	exit := hbridge.Wait()
	if problem != nil {
		return nil, problem
	}
	if result == nil {
		return nil, errors.Join(errors.New("hbridge printed no result"), exit)
	}
	return result, nil // The exit code only repeats what the result says.
}

func readEvents(output io.Reader, handle func(Event) error) (*Result, error) {
	var result *Result
	for events := json.NewDecoder(output); ; {
		var event Event
		if err := events.Decode(&event); err == io.EOF {
			return result, nil
		} else if err != nil {
			return nil, err
		}
		if event.Type == "done" {
			result = event.Result
		}
		if err := handle(event); err != nil {
			return nil, err
		}
	}
}

func executable() string {
	if path := os.Getenv("HBRIDGE_BIN"); path != "" {
		return path
	}
	return "hbridge"
}

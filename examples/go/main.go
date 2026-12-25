package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"net"
	"net/http"
	"os"
	"os/signal"
	"strings"
	"syscall"
	"time"
)

const (
	maxRunning   = 2 // Each agent may use up to 4 GB of memory.
	maxBodyBytes = 64 * 1024
	runTimeout   = 5 * time.Minute
)

type app struct {
	workspace string // The directory that the agent can read.
	port      string
	slots     chan struct{}
}

type question struct {
	Prompt  string `json:"prompt"`
	Session string `json:"session"`
}

// message is one line of an answer: "text" while the agent writes, then one "done" or "error".
type message struct {
	Type    string `json:"type"`
	Text    string `json:"text,omitempty"`
	Session string `json:"session,omitempty"`
	Kind    string `json:"kind,omitempty"`
}

// spec chooses everything except the prompt and the conversation to continue.
func (a *app) spec(q question) Spec {
	return Spec{
		Harness:    "claude",
		Prompt:     q.Prompt,
		Resume:     q.Session,
		Cwd:        a.workspace,
		Permission: "read-only",
		Sandbox:    Sandbox{Kind: "docker", Home: "example-app"},
		TimeoutMs:  runTimeout.Milliseconds(),
		Label:      "example-app",
	}
}

func (a *app) ask(w http.ResponseWriter, r *http.Request) {
	// Other websites in your browser can reach local ports, so accept only what this app's own pages send.
	if r.Host != "127.0.0.1:"+a.port && r.Host != "localhost:"+a.port {
		reject(w, http.StatusForbidden, "Unknown host.")
		return
	}
	if !strings.HasPrefix(r.Header.Get("Content-Type"), "application/json") {
		reject(w, http.StatusUnsupportedMediaType, "Send JSON.")
		return
	}
	select {
	case a.slots <- struct{}{}:
		defer func() { <-a.slots }()
	default:
		reject(w, http.StatusTooManyRequests, "Other agents are still working. Try again later.")
		return
	}

	var q question
	err := json.NewDecoder(http.MaxBytesReader(w, r.Body, maxBodyBytes)).Decode(&q)
	var tooLarge *http.MaxBytesError
	if errors.As(err, &tooLarge) {
		reject(w, http.StatusRequestEntityTooLarge, "The request is too large.")
		return
	}
	if err != nil || strings.TrimSpace(q.Prompt) == "" {
		reject(w, http.StatusBadRequest, `Send a non-empty "prompt", and optionally a "session".`)
		return
	}
	a.streamAnswer(w, r, q)
}

func (a *app) streamAnswer(w http.ResponseWriter, r *http.Request, q question) {
	w.Header().Set("Content-Type", "application/x-ndjson")
	lines := json.NewEncoder(w)
	send := func(m message) error {
		if err := lines.Encode(m); err != nil {
			return err
		}
		return http.NewResponseController(w).Flush()
	}

	// The request's context ends when the client disconnects or the app closes.
	result, err := RunAgent(r.Context(), a.spec(q), func(event Event) error {
		if event.Type != "text" {
			return nil
		}
		return send(message{Type: "text", Text: event.Text})
	})
	switch {
	case r.Context().Err() != nil: // Nobody waits for the answer anymore.
	case err != nil:
		log.Print("Request failed: ", err)
		send(message{Type: "error", Kind: "agent"})
	case result.OK: // Only the result decides whether the run succeeded.
		send(message{Type: "done", Session: result.SessionID})
	case result.Error != nil:
		log.Print("Agent run failed: ", result.Error.Message)
		send(message{Type: "error", Kind: result.Error.Kind})
	default:
		log.Print("Agent run failed: required cleanup failed")
		send(message{Type: "error", Kind: "agent"})
	}
}

func reject(w http.ResponseWriter, status int, problem string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	json.NewEncoder(w).Encode(map[string]string{"error": problem})
}

func main() {
	a := &app{workspace: os.Getenv("AGENT_WORKSPACE"), port: os.Getenv("PORT"), slots: make(chan struct{}, maxRunning)}
	if a.workspace == "" {
		log.Fatal("Set AGENT_WORKSPACE to the directory that the agent can read.")
	}
	if a.port == "" {
		a.port = "3000"
	}

	running, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()
	routes := http.NewServeMux()
	routes.HandleFunc("POST /ask", a.ask)
	server := &http.Server{
		Addr:        "127.0.0.1:" + a.port,
		Handler:     routes,
		BaseContext: func(net.Listener) context.Context { return running },
	}
	closed := make(chan error, 1)
	go func() {
		<-running.Done()
		// Waits for the requests, and so until the agents' containers are gone.
		limit, cancel := context.WithTimeout(context.Background(), cleanupTime)
		defer cancel()
		closed <- server.Shutdown(limit)
	}()

	fmt.Println("Listening on http://" + server.Addr)
	if err := server.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	if err := <-closed; err != nil {
		log.Fatal(err)
	}
}

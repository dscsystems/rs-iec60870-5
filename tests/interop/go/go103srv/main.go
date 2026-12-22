// Copyright (c) 2026 Ricardo Olsen / DSC Systems. All rights reserved.
// Source-available under the DSC Systems Source-Available License; see LICENSE.
//
// go103srv is an IEC 60870-5-103 protection device built on go-iecp5, carried
// over the TCP encapsulation transport.
//
// Usage: go103srv
package main

import (
	"encoding/json"
	"fmt"
	"net"
	"os"
	"sync"
	"time"

	"github.com/riclolsen/go-iecp5/cs103"
)

var out = struct {
	sync.Mutex
	enc *json.Encoder
}{enc: json.NewEncoder(os.Stdout)}

func emit(event map[string]interface{}) {
	out.Lock()
	defer out.Unlock()
	_ = out.enc.Encode(event)
	_ = os.Stdout.Sync()
}

// deviceAddr is the link and common address of the device.
const deviceAddr byte = 3

type device struct{}

func (device) InterrogationHandler(_ *cs103.Server, scn byte) ([]cs103.TimeTaggedInfo, error) {
	emit(map[string]interface{}{"event": "interrogation", "scn": scn})
	return []cs103.TimeTaggedInfo{{
		Fun: cs103.FunOvercurrentProtection, Inf: cs103.InfAutoRecloserActive,
		Dpi: cs103.DPIOff, Time: time.Now(),
	}}, nil
}

func (device) CommandHandler(_ *cs103.Server, cmd cs103.GeneralCommandInfo) error {
	emit(map[string]interface{}{
		"event": "command", "fun": cmd.Fun, "inf": cmd.Inf,
		"dco": byte(cmd.Dco), "rii": cmd.Rii,
	})
	return nil
}

func (device) TimeSyncHandler(_ *cs103.Server, t time.Time) error {
	emit(map[string]interface{}{"event": "time_sync", "time": t.UTC().Format(time.RFC3339Nano)})
	return nil
}

func (device) ASDUHandler(*cs103.Server, *cs103.ASDU) error    { return nil }
func (device) ASDUHandlerAll(*cs103.Server, *cs103.ASDU) error { return nil }

func main() {
	// The server does not report its bound address, so pick the port first.
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		fmt.Fprintln(os.Stderr, "listen:", err)
		os.Exit(1)
	}
	addr := l.Addr().String()
	_ = l.Close()

	cfg := cs103.DefaultServerConfig()
	cfg.Transport = cs103.TransportTCPServer
	cfg.TCP = cs103.TCPConfig{Address: addr}
	cfg.LinkAddress = deviceAddr
	cfg.Identification = cs103.IdentificationInfo{
		Fun: cs103.FunOvercurrentProtection, ASCII: "GORELAY",
	}
	srv, err := cs103.NewServer(device{}, cfg)
	if err != nil {
		fmt.Fprintln(os.Stderr, "bad config:", err)
		os.Exit(2)
	}
	srv.SetLogMode(os.Getenv("IECP5_DEBUG") != "")
	if err := srv.Start(); err != nil {
		fmt.Fprintln(os.Stderr, "start failed:", err)
		os.Exit(1)
	}
	time.Sleep(200 * time.Millisecond)
	emit(map[string]interface{}{"event": "ready", "addr": addr})

	for range time.Tick(100 * time.Millisecond) {
		if !srv.IsLinkActive() {
			continue
		}
		_ = srv.SendMeasurands(cs103.TypMeasurandsI, cs103.MeasurandsInfo{
			Fun: cs103.FunOvercurrentProtection, Inf: cs103.InfMeasurandI,
			Values: []cs103.Measurand{cs103.NewMeasurand(0.5), cs103.NewMeasurand(-0.25)},
		})
	}
}

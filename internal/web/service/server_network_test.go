package service

import (
	"testing"
	"time"

	"github.com/shirou/gopsutil/v4/net"
)

func TestNetworkRateIgnoresCounterResetsAndInterfaceChanges(t *testing.T) {
	start := time.Unix(1, 0)
	previous := &Status{}
	previous.applyNetworkCounters(start, []net.IOCountersStat{
		{Name: "eth0", BytesSent: 1000, BytesRecv: 2000, PacketsSent: 100, PacketsRecv: 200},
		{Name: "eth1", BytesSent: 900000, BytesRecv: 3000, PacketsSent: 900, PacketsRecv: 60},
		{Name: "eth2", BytesSent: 800000, BytesRecv: 900000},
	}, nil)
	if previous.NetIO.Up != 0 || previous.NetIO.Down != 0 {
		t.Fatalf("first sample is a baseline, got %+v", previous.NetIO)
	}
	current := &Status{}
	counters := []net.IOCountersStat{
		{Name: "eth0", BytesSent: 1500, BytesRecv: 3000, PacketsSent: 110, PacketsRecv: 220},
		{Name: "eth1", BytesSent: 2, BytesRecv: 3250, PacketsSent: 1, PacketsRecv: 65},
		{Name: "eth3", BytesSent: 4000000, BytesRecv: 6000000},
		{Name: "lo", BytesSent: 7000000, BytesRecv: 8000000},
	}
	current.applyNetworkCounters(start.Add(2500*time.Millisecond), counters, previous)
	want := [4]uint64{200, 500, 4, 10}
	got := [4]uint64{current.NetIO.Up, current.NetIO.Down, current.NetIO.PktUp, current.NetIO.PktDown}
	if got != want {
		t.Fatalf("network rates = %v, want %v", got, want)
	}
	if current.NetTraffic.Sent != 4001502 || current.NetTraffic.Recv != 6006250 {
		t.Fatalf("network totals = %+v", current.NetTraffic)
	}
	duplicate := &Status{}
	duplicate.applyNetworkCounters(start, counters, previous)
	if duplicate.NetIO.Up != 0 || duplicate.NetIO.Down != 0 {
		t.Fatalf("zero-length sample produced a rate: %+v", duplicate.NetIO)
	}
}

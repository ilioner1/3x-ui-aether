package service

import (
	"strings"
	"time"

	"github.com/shirou/gopsutil/v4/net"
)

type networkCounterSample struct {
	sampledAt time.Time
	byName    map[string]net.IOCountersStat
}

// Match interfaces across samples so adding, removing, or resetting one
// counter does not distort rates from the other interfaces.
func (status *Status) applyNetworkCounters(at time.Time, counters []net.IOCountersStat, previous *Status) {
	status.networkSample = networkCounterSample{sampledAt: at, byName: make(map[string]net.IOCountersStat, len(counters))}
	var elapsed float64
	if previous != nil {
		elapsed = at.Sub(previous.networkSample.sampledAt).Seconds()
	}
	var sent, recv, pktSent, pktRecv uint64
	for _, current := range counters {
		if isVirtualInterface(strings.ToLower(current.Name)) {
			continue
		}
		status.networkSample.byName[current.Name] = current
		status.NetTraffic.Sent += current.BytesSent
		status.NetTraffic.Recv += current.BytesRecv
		status.NetTraffic.PktSent += current.PacketsSent
		status.NetTraffic.PktRecv += current.PacketsRecv

		if previous == nil || elapsed <= 0 {
			continue
		}
		old, exists := previous.networkSample.byName[current.Name]
		if !exists {
			continue
		}
		sent += networkCounterDelta(old.BytesSent, current.BytesSent)
		recv += networkCounterDelta(old.BytesRecv, current.BytesRecv)
		pktSent += networkCounterDelta(old.PacketsSent, current.PacketsSent)
		pktRecv += networkCounterDelta(old.PacketsRecv, current.PacketsRecv)
	}
	if elapsed > 0 {
		status.NetIO.Up = uint64(float64(sent) / elapsed)
		status.NetIO.Down = uint64(float64(recv) / elapsed)
		status.NetIO.PktUp = uint64(float64(pktSent) / elapsed)
		status.NetIO.PktDown = uint64(float64(pktRecv) / elapsed)
	}
}

func networkCounterDelta(previous, current uint64) uint64 {
	if current < previous {
		return 0
	}
	return current - previous
}

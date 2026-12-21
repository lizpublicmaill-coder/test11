package main

import (
	"bytes"
	"encoding/binary"
	"strconv"
	"sync/atomic"

	"github.com/Teages/vTablet/internal/logger"
	"github.com/Teages/vTablet/internal/pointer"
	"github.com/Teages/vTablet/internal/protocol"
	"golang.org/x/net/websocket"
)

var clientCount atomic.Int32

func pointerServices(screenUid string, c *websocket.Conn) {
	defer c.Close()

	pd, err := pointer.Create(screenUid)
	if logger.Catch(err) {
		return
	}

	updateConnectState(int(clientCount.Add(1)))
	defer func() {
		updateConnectState(int(clientCount.Add(-1)))
		pd.Destroy()
	}()

	respond := func(msg string) {
		_, werr := c.Write([]byte(msg))
		logger.Catch(werr)
	}

	handle := func(motionType uint16, motionCode uint16, motionValue int32) {
		switch protocol.EventType(motionType) {
		case protocol.EvSyn:
			switch protocol.Syn(motionCode) {
			case protocol.SynReport:
				logger.Catch(pd.Update())
			case protocol.SynPing:
				respond(strconv.Itoa(int(motionValue)))
			}
		case protocol.EvAbs:
			switch protocol.Abs(motionCode) {
			case protocol.AbsX:
				pd.X = motionValue
			case protocol.AbsY:
				pd.Y = motionValue
			case protocol.AbsPressure:
				if motionValue < 0 {
					motionValue = 0
				}
				pd.Pressure = uint32(motionValue)
			case protocol.AbsTiltX:
				pd.TiltX = motionValue
			case protocol.AbsTiltY:
				pd.TiltY = motionValue
			default:
				logger.Error("Unknown abs code: %d", motionCode)
			}
		}
	}

	buf := make([]byte, 4096)
	for {
		n, rerr := c.Read(buf)
		if logger.Catch(rerr) {
			return
		}

		// Pointer event: type(2) code(2) value(4), big endian; several per frame.
		msg := buf[:n]
		for i := 0; i+8 <= len(msg); i += 8 {
			motionType := binary.BigEndian.Uint16(msg[i : i+2])
			motionCode := binary.BigEndian.Uint16(msg[i+2 : i+4])
			var motionValue int32
			_ = binary.Read(bytes.NewReader(msg[i+4:i+8]), binary.BigEndian, &motionValue)
			handle(motionType, motionCode, motionValue)
		}
	}
}

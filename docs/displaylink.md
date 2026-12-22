# DisplayLink DL-1x5 USB 2.0 Protocol

**Unofficial technical reference for driver, decoder and emulator development**  
**Scope:** DisplayLink DL-1x5 USB 2.0 devices  
**Reference implementation:** `crates/displaylink` (device emulator) and `crates/dldecode` (compressed-write decoder) in this repository

This document describes the USB control interface, device capability descriptor, graphics command stream, memory organization and display registers of the DL-1x5 family, as a wire-format reference for implementing and testing software. Where host behavior is described, it matches the Linux `udlfb` driver and the Windows driver streams handled by the reference implementation.

The description covers this device generation only. Newer DisplayLink products use different protocols.

## Contents

- [1. Protocol architecture](#1-protocol-architecture)
- [2. Binary conventions](#2-binary-conventions)
- [3. USB control interface](#3-usb-control-interface)
- [4. Device capability descriptor (0x5F)](#4-device-capability-descriptor-0x5f)
- [5. Graphics command stream](#5-graphics-command-stream)
- [6. Memory organization](#6-memory-organization)
- [7. Register map](#7-register-map)
- [8. Implementation guidance](#8-implementation-guidance)
- [9. Test vectors](#9-test-vectors)

## 1. Protocol architecture

The interface has two logical paths: a USB control path for device management, and a graphics command stream for rendering and display configuration.

```mermaid
flowchart LR
    H[Host driver] -->|USB control requests| C[Device control interface]
    C --> E[EDID access]
    C --> R[RAM and status]
    H -->|Graphics command stream| D[Command decoder]
    D --> M[Graphics memory]
    D --> V[Display registers]
    M --> O[Display output]
    V --> O
```

The diagram is a functional model of the documented interfaces, not a hardware block diagram.

The command stream supports direct pixel writes, repeated-color runs, copies within graphics memory, mixed literal/repeat encoding and table-based compression. These primitives let a host update selected regions instead of sending a complete frame for each change.

Device configuration includes display timing, framebuffer locations, line stride, color depth and output blanking. A vendor-specific descriptor advertises capabilities and parameters.

## 2. Binary conventions

All hexadecimal values are written with a `0x` prefix in field descriptions; byte dumps omit the prefix. Offsets in packet layout tables are zero-based byte offsets from the start of the indicated structure.

| Type | Size | Encoding |
| --- | ---: | --- |
| `u8` | 1 byte | Unsigned integer |
| `u16le` | 2 bytes | Unsigned, little-endian |
| `i16le` | 2 bytes | Signed, little-endian |
| `u16be` | 2 bytes | Unsigned, big-endian |
| `u24be` | 3 bytes | Unsigned, big-endian |
| `u32le` | 4 bytes | Unsigned, little-endian |
| `count8` | 1 byte | Wrapped count: `1..255` as written, `0` means 256 |
| `rgb323` | 1 byte | 8-bit pixel of the 8-bit framebuffer (section 6.2) |
| `rgb565be` | 2 bytes | 16-bit RGB565 pixel, big-endian |
| `lfsr16` | 2 bytes | LFSR-encoded timing value, big-endian (section 7.1) |
| `bytes[n]` | n bytes | Byte array |
| `bitstream` | Variable | Packed bits, least significant bit of each byte first (section 5.7) |

An ordinary `u8` is **not** a wrapped count; only fields typed `count8` use the `0 = 256` rule.

Standard USB setup-packet fields `wValue`, `wIndex` and `wLength` use little-endian serialization on the wire, independently of endianness inside proprietary payloads. Tables in section 3 show logical field values, not byte dumps.

RGB565 pixels use conventional packing (`R[15:11]`, `G[10:5]`, `B[4:0]`).

## 3. USB control interface

### 3.1 Setup packet

Control requests use the standard eight-byte USB setup packet:

| Offset | Size | Field | Meaning |
| ---: | ---: | --- | --- |
| 0 | 1 | `bmRequestType` | Direction, request type and recipient |
| 1 | 1 | `bRequest` | Request identifier |
| 2 | 2 | `wValue` | Request-specific value |
| 4 | 2 | `wIndex` | Request-specific index |
| 6 | 2 | `wLength` | Data-stage length in bytes |

DisplayLink requests use two vendor-specific, device-recipient request types:

- `0xC0`: device-to-host (IN).
- `0x40`: host-to-device (OUT).

### 3.2 Requests

`offset`, `address`, `length`, `p1`, `p2` and `p` are caller-supplied parameters. Fixed values are shown in hexadecimal. `swap16(x)` exchanges the two bytes of a 16-bit value.

| Operation | Type | Request | `wValue` | `wIndex` | `wLength` |
| --- | --- | --- | --- | --- | --- |
| Read EDID block | `0xC0` | `0x02` | `swap16(offset)` | `0x10A1` | `length + 1` |
| Read EDID byte | `0xC0` | `0x02` | `offset << 8` | `0x00A1` | `2` |
| Write RAM | `0x40` | `0x03` | `0x0000` | `address` | `length` |
| Read RAM | `0xC0` | `0x04` | `0x0000` | `address` | `length` |
| Descriptor checksum | `0xC0` | `0x05` | `0x0000` | `0x0002` | `4` |
| Device status / capabilities | `0xC0` | `0x06` | `0x0000` | `0x0000` | `4` |
| Set encryption key | `0x40` | `0x12` | `0x0000` | `0x0000` | `16` |

The vendor descriptor itself is read with the standard `GET_DESCRIPTOR` request (`0x80 0x06`, `wValue = 0x5F00`). If that request fails, `udlfb` looks for a descriptor of type `0x5F` among the extra descriptors of the active interface.

#### EDID access (`0x02`)

EDID (Extended Display Identification Data) is read through either the block or single-byte request form. The reference implementation reads the offset as `swap16(wValue)` for either `wIndex`. The single-byte form encodes offsets 0 to 255, for which `swap16(offset)` equals `offset << 8`; `udlfb` uses it to read the 128-byte base block, offsets 0 to 127. The response begins with a status byte:

```text
+--------+-----------------------+
| status | EDID bytes            |
| 1 byte | wLength - 1 bytes     |
+--------+-----------------------+
```

`0x00` indicates success. A nonzero status reports a failed read; the reference implementation returns `0x01` followed by zero bytes when the requested range lies outside the EDID.

The block form reads `length` bytes starting at `offset`. The single-byte form (`wLength = 2`) returns the status byte followed by one EDID byte; `udlfb` reads the EDID one byte at a time with it.

#### RAM access (`0x03`, `0x04`)

The RAM address is supplied in `wIndex`. For writes, the OUT data stage contains `length` bytes. For reads, the IN data stage returns `length` bytes. RAM contains the register window (section 6.1); graphics memory is written only through the command stream. The reference implementation reads zeros and drops writes for accesses beyond the 64 KiB RAM.

#### Descriptor checksum (`0x05`)

The device returns a checksum of the vendor descriptor `0x5F`, computed over the descriptor without its first two bytes (`bLength` and `bDescriptorType`), as a 32-bit little-endian value. The host compares it with its own computation:

```python
def descriptor_checksum(descriptor: bytes) -> bytes:
    c = 0
    for v in descriptor[2:]:
        c ^= -((v ^ c) & 1) & 0x101E
        for k in range(1, 8):
            c = (-(((v >> k) ^ (c >> 1)) & 1) & 0x101E) ^ (c >> 1)
        c >>= 1
    return c.to_bytes(4, "little", signed=True)
```

#### Encryption key (`0x12`)

The request carries a 16-byte OUT payload: a 128-bit encryption key. `udlfb` sends it before its first mode set and calls it the standard channel:

```text
57 CD DC A7 1C 88 5E 15 60 FE C6 97 16 3D 47 F2
```

The Windows driver sends either that key or this one:

```text
47 3D 16 97 C6 FE 60 15 5E 88 1C A7 DC B7 6F F2
```

Both are null keys: with them the graphics stream is not encrypted. The reference implementation accepts the request and decodes the stream as is.

### 3.3 Device status word (`0x06`)

The four-byte IN response is interpreted as `u32le`. Bit 0 is the least significant bit of the resulting integer.

| Bits | Mask | Field | Interpretation |
| --- | --- | --- | --- |
| 0 | `0x00000001` | Reconfigure | `0`: no; `1`: descriptor `0x5F` required |
| 7 | `0x00000080` | ProtocolErrors | `0`: yes; `1`: no (active-low indication) |
| 15:8 | `0x0000FF00` | Chip-specific status | `CfgRetries` for Micro; `FifoStatus` for FPGA |
| 18:16 | `0x00070000` | Blanking | See table below |
| 24 | `0x01000000` | Color-depth mapping | Selects interpretation of register `0x00` |
| 29:28 | `0x30000000` | Boot type | See table below |
| 31:30 | `0xC0000000` | Chip type | See table below |

Other bits and unlisted field values are reserved: preserve them in diagnostics without assigning meanings. Devices have been observed reporting bits 12 and 14 set (`0x00005000`); the reference implementation always sets those bits, ASIC chip type and Standalone boot type, and sets Reconfigure only when its vendor descriptor is registered.

**Blanking state**

| Value | Meaning |
| --- | --- |
| `0b000` | None |
| `0b001` | Black |
| `0b011` | Suspend |
| `0b101` | Standby |
| `0b110` | TempPowerOff |
| `0b111` | PowerOff |

**Boot and chip type**

| Value | Boot type (bits 29:28) | Chip type (bits 31:30) |
| --- | --- | --- |
| `0b00` | Micro | Reserved |
| `0b01` | Reserved | Micro |
| `0b10` | Reserved | FPGA |
| `0b11` | Standalone | ASIC |

**Color-depth register mapping**

| Status bit 24 | 16-bit mode | 24-bit mode | Other values |
| --- | --- | --- | --- |
| `0` | `0x00` | `0x01` | `0x0A`, `0x0B` |
| `1` | `0x08` | `0x09` | `0x0C`, `0x0D` |

The table gives the values to write to register `0x00`. The 24-bit framebuffer layout is described in section 6.2.

Example extraction (Python, independent of USB library):

```python
def decode_status(data: bytes) -> dict:
    if len(data) != 4:
        raise ValueError("Expected a four-byte device status")
    s = int.from_bytes(data, "little")
    return {
        "raw": s,
        "reconfigure": bool(s & 1),
        "protocol_errors": not bool(s & (1 << 7)),
        "chip_specific_status": (s >> 8) & 0xFF,
        "blanking": (s >> 16) & 7,
        "color_depth_mapping": (s >> 24) & 1,
        "boot_type": (s >> 28) & 3,
        "chip_type": (s >> 30) & 3,
    }
```

### 3.4 Other requests

Host drivers also issue the following requests. The reference implementation answers the IN requests with a zero-length data stage and accepts the OUT requests without side effects.

| Type | Request | `wValue` | `wIndex` | `wLength` |
| --- | --- | --- | --- | --- |
| `0x40` | `0x03` | `p1 & 0xFF` | `p2 & 0xFF` | `0` |
| `0x40` | `0x07` | `0x0000` | `offset` | `0` |
| `0x40` | `0x07` | `0x007F` | `0x0005` | `0` |
| `0x40` | `0x07` | `0x007F` | `0x0000` | `0` |
| `0xC0` | `0x08` | `0x0000` | `offset` | `1` |
| `0x40` | `0x0E` | `0x0005` | `0x0005` | `0` |
| `0x40` | `0x0E` | `0x000B` | `0x0005` | `0` |
| `0x40` | `0x10` | `0x0001` | `0x0000` | `0` |
| `0x40` | `0x11` | `0x0000` | `0x0000` | `0` |
| `0xC0` | `0x13` | `p & 0xFFFF` | `p >> 16` | `4` |
| `0x40` | `0x14` | `0x0000` | `0x0000` | `0` |
| `0x40` | `0x15` | `0x0000` | `0x0381` | `0` |
| `0x40` | `0x15` | `0x0000` | `0x0881` | `0` |
| `0x40` | `0x15` | `0x0000` | `0x4000` | `0` |

For `0x13`, `p` is a 32-bit parameter divided between the two 16-bit setup fields. Request `0x14` can also arrive with an OUT data stage; the reference implementation reads and discards it.

## 4. Device capability descriptor (0x5F)

The optional vendor descriptor identifies device parameters and supported rendering protocols. Its descriptor type is `0x5F`. Status bit 0 (Reconfigure) tells the host that the descriptor is required; hosts can verify the descriptor with request `0x05`. `udlfb` reads and parses the descriptor without those requests, and also works with devices that have none.

### 4.1 Header and records

| Offset | Size | Type | Field | Value / meaning |
| ---: | ---: | --- | --- | --- |
| 0 | 1 | `u8` | `bLength` | Total descriptor length |
| 1 | 1 | `u8` | `bDescriptorType` | `0x5F` |
| 2 | 2 | `u16le` | `version` | `0x0001` |
| 4 | 1 | `u8` | `dataLength` | `bLength - 2` |
| 5 | Variable | Record array | Capability records | Type, length, data |

Each record has the following layout, relative to its own start:

| Offset | Size | Type | Field |
| ---: | ---: | --- | --- |
| 0 | 2 | `u16le` | `type` |
| 2 | 1 | `u8` | `length` |
| 3 | `length` | `bytes[length]` | `data` |

A record consumes `3 + length` bytes, and the next record immediately follows it. `dataLength` counts every byte after `bLength` and `bDescriptorType`, so it is three bytes larger than the record area (`bLength - 5`). Parsers bound the record walk by `bLength` and the received buffer length.

### 4.2 Capability type registry

Payloads listed as `bytes[length]` are opaque: keep them as raw bytes.

| Type | Name | Payload |
| --- | --- | --- |
| `0x0000` | RenderingProtocolVersion | `i16le` |
| `0x0001` | Raw mode | `u8` |
| `0x0002` | RL mode | `u8` |
| `0x0003` | RawRL mode | `u8` |
| `0x0004` | RLX mode | `u8` |
| `0x0005` | DIFF mode | `u8` |
| `0x0006` | DIFF padding | `bytes[length]` |
| `0x0007` | RDIFF flags | `bytes[length]` |
| `0x0100` | Ob type | `bytes[length]` |
| `0x0101` | Ob method | `bytes[length]` |
| `0x0102` | Ob taps | `bytes[length]` |
| `0x0103` | Ob length | `bytes[length]` |
| `0x0104` | Ob cycles | `bytes[length]` |
| `0x0200` | MaxArea | `u32le` (pixels) |
| `0x0201` | MaxWidth | `u32le` (pixels) |
| `0x0202` | MaxHeight | `u32le` (pixels) |
| `0x0203` | MaxPixelClock | `bytes[length]` |
| `0x0204` | MinPixelClock | `bytes[length]` |
| `0x0300` | VideoRAMStart | `bytes[length]` |
| `0x0301` | VideoRAMEnd | `bytes[length]` |
| `0x0302` | RAMBandwidth | `bytes[length]` |
| `0x0400` | Chip ID | `bytes[4]` |
| `0x0401` | ProtoEngineChannels | `bytes[length]` |
| `0x0402` | Min SW version | `bytes[length]` |
| `0x0403` | Min SW revision | `bytes[length]` |
| `0x0500` | ModeRegisterSize | `bytes[length]` |
| `0x0501` | BigEndianFrequency | `bytes[length]` |
| `0x0502` | SyncPulsePolarity688 | `bytes[length]` |
| `0x0600` | Extended EDID | `bytes[length]` |
| `0x0601` | AVI infoframe | `bytes[length]` |

The reference implementation exposes a version 1 descriptor with the three records MaxArea, MaxWidth and MaxHeight. `udlfb` reads only MaxArea, which it uses as the pixel limit for display modes.

### 4.3 Record parser

The following parser keeps every record, including opaque ones, as raw bytes.

```python
def parse_descriptor(data: bytes) -> dict:
    if len(data) < 5 or data[1] != 0x5F:
        raise ValueError("Invalid DisplayLink descriptor header")
    end = data[0]
    if not 5 <= end <= len(data):
        raise ValueError("Invalid descriptor length")
    records = []
    pos = 5
    while pos < end:
        if end - pos < 3:
            raise ValueError("Truncated capability header")
        kind = int.from_bytes(data[pos:pos + 2], "little")
        size = data[pos + 2]
        pos += 3
        if size > end - pos:
            raise ValueError("Truncated capability payload")
        records.append((kind, data[pos:pos + size]))
        pos += size
    return {
        "version": int.from_bytes(data[2:4], "little"),
        "data_length": data[4],
        "data_length_valid": data[4] == end - 2,
        "records": records,
    }
```

## 5. Graphics command stream

### 5.1 Framing and opcode registry

The host sends the command stream as bulk OUT transfers. Every command starts with the synchronization byte `0xAF`, followed by a one-byte opcode and opcode-specific payload.

```text
+--------+--------+---------------------------+
| 0xAF   | opcode | payload                   |
| 1 byte | 1 byte | length depends on opcode  |
+--------+--------+---------------------------+
```

There is no universal payload-length field. Command boundaries follow from the opcode and payload structure. A command can span transfers: the decoder keeps the incomplete tail of one transfer and prepends it to the next. The reference decoders carry at most 64 KiB and drop a longer incomplete tail.

| Operation | 8-bit pixel opcode | 16-bit pixel opcode |
| --- | --- | --- |
| Literal pixel write | `0x60` | `0x68` |
| Repeated-color fill | `0x61` | `0x69` |
| Graphics-memory copy | `0x62` | `0x6A` |
| Mixed literal/run-length write | `0x63` | `0x6B` |
| Table-compressed write | `0x70` | `0x78` |

| Other opcode | Function |
| --- | --- |
| `0x20` | Write register |
| `0xA0` | Flush pipe |
| `0xAF` | No operation |
| `0xE0` | Load decompression table |

In the shared layouts below, `pixel` is `rgb323` for an 8-bit opcode and `rgb565be` for a 16-bit opcode. `P` denotes the pixel size in bytes (1 or 2). Graphics offsets are `u24be` byte addresses in graphics memory (section 6.2).

### 5.2 Register write (`0x20`)

```text
AF 20 | address:u8 | value:u8
```

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 1 | `0xAF` |
| 1 | 1 | `0x20` |
| 2 | 1 | Register address |
| 3 | 1 | Register value |

Total length: **4 bytes**. A single command writes one register byte; multi-byte register fields take one command per byte. Section 7.3 describes when register values take effect.

### 5.3 Literal pixel write (`0x60`, `0x68`)

```text
AF opcode | offset:u24be | count:count8 | pixels[count]
```

| Offset | Size | Field |
| ---: | ---: | --- |
| 2 | 3 | Destination offset |
| 5 | 1 | Pixel count |
| 6 | `N × P` | Literal pixel array |

`N` is the decoded count. Total command length: `6 + N × P` bytes. The operation writes `N` pixels beginning at the destination offset.

### 5.4 Repeated-color fill (`0x61`, `0x69`)

```text
AF opcode | offset:u24be | total_count:count8
          | (run_count:count8, pixel) ...
```

Each run occupies `1 + P` bytes and writes `run_count` copies of its pixel. Runs follow one another until their counts reach the command's total pixel count; there is no separate run-count field or terminator. Encoders emit runs that sum exactly to the total. If the last run passes the total, the reference implementation writes the whole run and ends the command there.

For `K` runs, total command length is `6 + K × (1 + P)` bytes.

### 5.5 Graphics-memory copy (`0x62`, `0x6A`)

```text
AF opcode | target_offset:u24be | count:count8 | source_offset:u24be
```

| Offset | Size | Field |
| ---: | ---: | --- |
| 2 | 3 | Destination offset |
| 5 | 1 | Number of pixels |
| 6 | 3 | Source offset |

Total length: **9 bytes**. The device copies `count × P` bytes within graphics memory. In the reference implementation, overlapping ranges behave like `memmove`: the destination receives the source contents as they were before the copy.

### 5.6 Mixed literal/run-length write (`0x63`, `0x6B`)

```text
AF opcode | offset:u24be | total_count:count8
          | (literal_count:count8, pixels[literal_count], repeat:u8) ...
```

Each chunk contains a literal pixel array followed by a repeat count: the number of **additional** copies of the chunk's last pixel. The repeat field is an ordinary `u8`, so `0` adds no copies. The repeat byte is omitted when the literal array completes the command's total output. Command size follows from walking the chunks.

```text
remaining = decode_count(total_count)
while remaining > 0:
    n = decode_count(read_u8())
    pixels = read_pixels(n)
    emit(pixels)
    remaining -= n
    if remaining <= 0:
        break
    r = read_u8()
    emit_repeat(pixels[-1], r)
    remaining -= r
```

### 5.7 Table-compressed pixel write (`0x70`, `0x78`)

```text
AF opcode | offset:u24be | total_count:count8 | table_lookup:bitstream
```

The bitstream walks the most recently loaded decompression table (section 5.8). A compressed write before any table load is a stream error.

The table is a set of nodes; each node has two branches, A (bit `0`) and B (bit `1`), and each branch holds a color increment and a jump to another node. Bits are read from each byte least significant bit first. Decoding a `0x78` (16-bit) command:

1. Start at node 8, with a 16-bit accumulator set to zero.
2. For each input bit, take branch A or B of the current node, add its color to the accumulator (modulo 2^16) and move to its jump node.
3. When the jump node is 0, emit the accumulator as the next pixel and continue at the start node. The accumulator keeps its value, so each pixel is the previous pixel plus the increments along its path.
4. Stop at the end of the byte in which the `total_count`-th pixel is produced. Pixels produced by the remaining bits of that byte are discarded, and the next command starts at the following byte.

The node state and accumulator reset at the start of every command. Because the end of a compressed command is found only by decoding it, a table whose branches never return to node 0 yields a command that does not end; the carry limit of section 5.1 bounds it.

A `0x70` (8-bit) command walks the same table from node 0, with the same jump and end rules. The reference implementation displays the 16-bit plane and walks `0x70` commands only to find the next command boundary.

### 5.8 Decompression table load (`0xE0`)

```text
AF E0 | 26 38 71 CD | padding:bytes[2] | length:u16be | entries[length]
```

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 2 | Command prefix and opcode |
| 2 | 4 | Fixed header `26 38 71 CD` |
| 6 | 2 | Padding |
| 8 | 2 | Table length (number of nodes) |
| 10 | `9 × length` | Nodes |

The table holds `length` nodes of nine bytes each, so the command size is `10 + 9 × length` bytes. The reference parser accepts `16 <= length <= 4096` and rejects a table outside that range or with a jump that is not a valid node index. It reports a different 4-byte header and still loads the table.

**Node layout**

| Byte offset | Bits | Field | Encoding |
| ---: | --- | --- | --- |
| 0-1 | All | `colorA` | `u16be` color increment |
| 2 | 7:0 | `repeatA` | `u8` |
| 3 | 7:5 | `unknownA` | 3 bits |
| 3 | 4:0 | `jumpA_msb` | 5 bits |
| 4 | 7:4 | `jumpA_lsb` | 4 bits |
| 4 | 3:0 | `jumpB_lsb` | 4 bits |
| 5-6 | All | `colorB` | `u16be` color increment |
| 7 | 7:0 | `repeatB` | `u8` |
| 8 | 7:5 | `unknownB` | 3 bits |
| 8 | 4:0 | `jumpB_msb` | 5 bits |

```text
Node byte 3: [ unknownA:3 | jumpA_msb:5 ]
Node byte 4: [ jumpA_lsb:4 | jumpB_lsb:4 ]
Node byte 8: [ unknownB:3 | jumpB_msb:5 ]
```

The jumps are nine-bit node indices:

```python
jump_a = ((node[3] & 0x1F) << 4) | (node[4] >> 4)
jump_b = ((node[8] & 0x1F) << 4) | (node[4] & 0x0F)
```

The reference decoder uses only the colors and jumps, and ignores `repeatA`, `repeatB`, `unknownA` and `unknownB`.

### 5.9 Flush, no-op and padding

```text
AF A0    Flush pipe
AF AF    No operation
```

The flush command is two bytes long, has no payload and marks the end of a batch of commands. The no-op is filler: the decoder consumes only the first `AF` and continues at the second, so a run of `AF` bytes leads into the command that follows (`AF AF A0` is a one-byte filler and a flush).

Transfers can also carry zero padding. A decoder skips `00 00` as two filler bytes and `00 AF` as one (the zero, continuing at the `AF`). `AF 00` is not padding: it is an unknown opcode.

An unknown opcode ends decoding of the current transfer: the rest of that transfer is dropped and the error is reported.

## 6. Memory organization

The device has three memory resources, each with its own address space.

| Resource | Capacity | Hexadecimal size | Interface |
| --- | ---: | ---: | --- |
| RAM | 64 KiB | `0x10000` bytes | USB control requests `0x03`, `0x04` |
| Registers | 256 bytes | `0x100` bytes | Graphics command `0x20`; RAM register window |
| Graphics memory | 16 MiB | `0x1000000` bytes | Pixel write, fill, copy and compressed commands |

### 6.1 RAM map

```text
RAM address space (64 KiB)
0x0000  +------------------------+
        | Device RAM             |
0xC300  +------------------------+
        | Register window        | 256 bytes
0xC3FF  +------------------------+  (last register byte)
0xC400  | Device RAM             |
0xFFFF  +------------------------+
```

The register window begins at RAM address `0xC300`: register `n` is RAM byte `0xC300 + n`. A register written through the command stream and the same byte written through request `0x03` hold the same storage.

### 6.2 Graphics memory and framebuffers

Graphics memory is byte-addressed: the 24-bit offsets of the pixel commands cover the full 16 MiB. The device scans out two framebuffers, each with its own base offset and line stride in bytes:

- The 16-bit framebuffer holds RGB565 pixels, two bytes each.
- The 8-bit framebuffer holds one byte per pixel. In 24-bit modes it carries the low-order color bits that extend each RGB565 pixel to 24 bits (3 red, 2 green and 3 blue bits, hence RGB323).

The address of a pixel is:

```text
pixel_offset = framebuffer_base + y * line_stride + x * bytes_per_pixel
```

For example, a tightly packed 16-bit 1024 × 768 framebuffer uses `2048` bytes per row and `1,572,864` bytes (1.5 MiB). `udlfb` places the 16-bit framebuffer at offset 0 and the 8-bit framebuffer at `fix.smem_len`, the size of its 16-bit framebuffer allocation. The reference implementation treats a line stride of 0 as a tightly packed row (`width × 2` or `width` bytes).

## 7. Register map

Addresses refer to the first byte of each field. Multi-byte fields are written one byte per register-write command. Unlisted addresses are reserved.

### 7.1 Display format and timing

| Address | Width | Encoding | Name / function |
| --- | ---: | --- | --- |
| `0x00` | 1 | `u8` | Color depth (section 3.3) |
| `0x01` | 2 | `lfsr16` | XDisplayStart |
| `0x03` | 2 | `lfsr16` | XDisplayEnd |
| `0x05` | 2 | `lfsr16` | YDisplayStart |
| `0x07` | 2 | `lfsr16` | YDisplayEnd |
| `0x09` | 2 | `lfsr16` | XEndCount |
| `0x0B` | 2 | `lfsr16` | HSyncStart |
| `0x0D` | 2 | `lfsr16` | HSyncEnd |
| `0x0F` | 2 | `u16be` | HPixels |
| `0x11` | 2 | `lfsr16` | YEndCount |
| `0x13` | 2 | `lfsr16` | VSyncStart |
| `0x15` | 2 | `lfsr16` | VSyncEnd |
| `0x17` | 2 | `u16be` | VPixels |
| `0x1B` | 2 | `u16le` | PixelClock5Khz |
| `0x1F` | 1 | `u8` | Blank output |

`HPixels` and `VPixels` are the active width and height in pixels. The display geometry of the framebuffer follows from them and the framebuffer registers; the `lfsr16` fields shape the output video signal.

**LFSR encoding.** The timing counters are 16-bit linear feedback shift registers that start at `0xFFFF`. A count `n` is encoded as the register state after `n` steps, and the state is written big-endian (high byte at the lower address):

```python
def lfsr16(count: int) -> int:
    v = 0xFFFF
    for _ in range(count):
        v = ((v << 1) | (((v >> 15) ^ (v >> 4) ^ (v >> 2) ^ (v >> 1)) & 1)) & 0xFFFF
    return v
```

For a mode with active size `xres × yres` and the usual margins and sync lengths (in pixels and lines), the timing registers take these counts:

| Register | Count |
| --- | --- |
| XDisplayStart | `xds = left_margin + hsync_len` |
| XDisplayEnd | `xds + xres` |
| YDisplayStart | `yds = upper_margin + vsync_len` |
| YDisplayEnd | `yds + yres` |
| XEndCount | `xds + xres + right_margin - 1` |
| HSyncStart | `1` |
| HSyncEnd | `hsync_len + 1` |
| YEndCount | `yres + upper_margin + lower_margin + vsync_len` |
| VSyncStart | `0` |
| VSyncEnd | `vsync_len` |

**Pixel clock.** `PixelClock5Khz` holds the pixel clock in units of 5 kHz, low byte first. A 65 MHz clock is `13000` (`0x32C8`), written as `C8` to register `0x1B` and `32` to register `0x1C`.

**Blanking.** Register `0x1F` takes these values:

| Value | Output |
| --- | --- |
| `0x00` | Unblanked |
| `0x01` | Blanked |
| `0x03` | Vertical sync suspended |
| `0x05` | Horizontal sync suspended |
| `0x07` | Powered down (leaving it requires a new mode set) |

### 7.2 Framebuffer configuration

| Address | Width | Encoding | Function |
| --- | ---: | --- | --- |
| `0x20` | 3 | `u24be` | Base offset of 16-bit framebuffer |
| `0x23` | 3 | `u24be` | Line stride of 16-bit framebuffer |
| `0x26` | 3 | `u24be` | Base offset of 8-bit framebuffer |
| `0x29` | 3 | `u24be` | Line stride of 8-bit framebuffer |

### 7.3 Register update

| Address | Width | Encoding | Function |
| --- | ---: | --- | --- |
| `0xFF` | 1 | `u8` | Registers update |

Register `0xFF` controls when register values take effect. `udlfb` writes `0x00` to it (lock) before a mode set and `0xFF` (unlock) afterwards:

```text
AF 20 FF 00    lock
...            color depth, framebuffer bases, timing, blanking
AF 20 FF FF    unlock
```

`udlfb` also wraps a blanking change in a lock and an unlock, and follows it with a dummy render command.

The reference implementation models the register as follows:

- A `0x00` write locks the registers: later writes are stored but not applied.
- A nonzero write applies all registers at once and emits a frame-sync event.
- While the register holds a nonzero value, every `AF 20` write is applied immediately.
- A request `0x03` write to the register window stores the bytes without applying them; they take effect with the next `AF 20` write that applies the registers.

### 7.4 Register region overview

| Address range (inclusive) | Content |
| --- | --- |
| `0x00`-`0x18` | Color depth, timing and active size |
| `0x19`-`0x1A` | Reserved |
| `0x1B`-`0x1C` | Pixel clock |
| `0x1D`-`0x1E` | Reserved |
| `0x1F` | Blank output |
| `0x20`-`0x2B` | Framebuffer configuration |
| `0x2C`-`0xFE` | Reserved |
| `0xFF` | Register update |

## 8. Implementation guidance

### 8.1 Component boundaries

| Component | Responsibility |
| --- | --- |
| USB transport | Enumerate and communicate with supported devices; submit control requests. |
| Capability parser | Read status and parse descriptor records; keep reserved bits and opaque records. |
| Display mode encoder | Produce register values from a display mode (section 7.1). |
| Command codec | Encode and decode opcode-specific layouts without mixing count and byte units. |
| Graphics backend | Model graphics memory and apply pixel writes, fills and copies. |
| Compression backend | Parse decompression tables and decode compressed bitstreams. |
| Diagnostics | Record raw packets, parse failures and device variants. |

In the reference implementation, `crates/displaylink` holds the device model (control requests, registers, command decoding and graphics memory) and `crates/dldecode` the compressed-write decoder.

### 8.2 Parser rules

- Check input bounds before reading every fixed or variable field.
- Require a valid command prefix at the expected boundary. The byte `0xAF` can occur inside payloads, so scanning for the next occurrence is not a reliable resynchronization strategy.
- Calculate pixel counts separately from encoded byte lengths. Apply the wrapped-count rule only to `count8` fields.
- Treat an incomplete command at the end of a transfer as data still to come, not as an error, and bound the carried bytes (64 KiB in the reference implementation). Drop them when the host disables the function: it starts over with a new command.
- For table loads, check the length range and the entry bytes against available data before allocating memory.
- Keep reserved status bits and opaque descriptor payloads.
- On an unknown opcode, report the byte position and drop the rest of the transfer instead of guessing a command length.
- Validate memory access against the 16 MiB graphics memory. Use arithmetic that cannot silently overflow or wrap.

### 8.3 Reference encoder for basic commands

The following Python code implements the wire formats for register writes, literal writes, fills and copies. Pixel arguments are already packed in wire format, which keeps channel packing separate from command serialization.

```python
def u24be(value: int) -> bytes:
    if not 0 <= value <= 0xFFFFFF:
        raise ValueError("Offset outside 24-bit range")
    return value.to_bytes(3, "big")


def count8(value: int) -> bytes:
    if not 1 <= value <= 256:
        raise ValueError("Pixel count must be between 1 and 256")
    return bytes([value & 0xFF])


def decode_count(value: int) -> int:
    if not 0 <= value <= 255:
        raise ValueError("Expected one unsigned byte")
    return value or 256


def register_write(address: int, value: int) -> bytes:
    return bytes([0xAF, 0x20, address, value])


def literal_write(offset: int, pixels: bytes, pixel_size: int) -> bytes:
    if pixel_size not in (1, 2) or len(pixels) % pixel_size:
        raise ValueError("Invalid pixel size or incomplete pixel")
    opcode = 0x60 if pixel_size == 1 else 0x68
    n = len(pixels) // pixel_size
    return bytes([0xAF, opcode]) + u24be(offset) + count8(n) + pixels


def fill(offset: int, runs: list[tuple[int, bytes]], pixel_size: int) -> bytes:
    if pixel_size not in (1, 2):
        raise ValueError("Invalid pixel size")
    payload = bytearray()
    total = 0
    for n, pixel in runs:
        if len(pixel) != pixel_size:
            raise ValueError("Invalid packed pixel")
        payload.extend(count8(n))
        payload.extend(pixel)
        total += n
    opcode = 0x61 if pixel_size == 1 else 0x69
    return bytes([0xAF, opcode]) + u24be(offset) + count8(total) + bytes(payload)


def copy_pixels(target: int, source: int, n: int, pixel_size: int) -> bytes:
    if pixel_size not in (1, 2):
        raise ValueError("Invalid pixel size")
    opcode = 0x62 if pixel_size == 1 else 0x6A
    return bytes([0xAF, opcode]) + u24be(target) + count8(n) + u24be(source)
```

The helpers check field ranges; the caller keeps commands within the configured framebuffers.

## 9. Test vectors

The examples in this section follow the layouts above and suit offline unit tests.

### 9.1 USB and capability parsing

| Case | Input bytes (hex) | Expected result |
| --- | --- | --- |
| Status request setup packet | `C0 06 00 00 00 00 04 00` | IN request `0x06`, four-byte response |
| EDID byte at offset `0x12` | `C0 02 00 12 A1 00 02 00` | Logical `wValue=0x1200`, `wIndex=0x00A1`, two-byte response |
| EDID byte response | `00 7F` | Successful response containing EDID byte `0x7F` |
| Device status response | `80 00 01 C0` | Raw `0xC0010080`: no protocol errors, Black, mapping 0, boot Micro, chip ASIC |
| Descriptor with Raw mode record | `09 5F 01 00 07 01 00 01 01` | Version 1, dataLength 7, type `0x0001`, one-byte payload `01` |
| Checksum of that descriptor | `09 5F 01 00 07 01 00 01 01` | Request `0x05` response `27 02 00 00` |

### 9.2 Graphics command vectors

Spaces separate individual bytes. Offsets are byte addresses in graphics memory, not screen coordinates.

| Case | Command bytes (hex) | Expected logical operation |
| --- | --- | --- |
| Register write | `AF 20 00 00` | Write value `0x00` to register `0x00` |
| 8-bit literal | `AF 60 00 01 00 03 11 22 33` | Write 3 packed pixels at offset `0x000100` |
| 16-bit literal | `AF 68 00 02 00 03 F8 00 07 E0 00 1F` | Write 3 pixels: red, green, blue |
| 8-bit fill | `AF 61 00 01 00 05 02 AA 03 BB` | Emit 2 pixels `AA`, then 3 pixels `BB` |
| 16-bit fill | `AF 69 00 02 00 04 04 F8 00` | Emit 4 red RGB565 pixels |
| 8-bit copy | `AF 62 00 02 00 05 00 01 00` | Copy 5 pixels from `0x000100` to `0x000200` |
| 16-bit copy | `AF 6A 00 04 00 04 00 02 00` | Copy 4 pixels from `0x000200` to `0x000400` |
| Wrapped fill count | `AF 69 00 00 00 00 00 00 00` | Emit 256 black pixels |
| Flush | `AF A0` | Flush pipe |
| No-op | `AF AF A0` | One filler byte, then a flush |

### 9.3 Mixed literal/run-length vectors

```text
AF 6B 00 02 00 05 02 F8 00 07 E0 03
```

This produces five RGB565 pixels: one red followed by four green. The literal chunk contains two pixels; the repeat field adds three copies of the last pixel.

```text
AF 63 00 01 00 02 02 AA BB
```

This produces two 8-bit pixels with no trailing repeat byte, because the literal chunk completes the total count.

### 9.4 Decompression table vectors

A single nine-byte node:

```text
F8 00 02 05 6A 07 E0 03 07
```

| Field | Parsed value |
| --- | --- |
| colorA | `0xF800` |
| repeatA | `2` |
| unknownA | `0` |
| jumpA | `0x056` |
| colorB | `0x07E0` |
| repeatB | `3` |
| unknownB | `0` |
| jumpB | `0x07A` |

A table-load header for the minimum table of 16 nodes:

```text
AF E0 26 38 71 CD 00 00 00 10 <16 nodes, 144 bytes>
```

The command is `10 + 9 × 16 = 154` bytes long. A table whose nodes include the node above needs at least `0x7B` (123) nodes, because jumpB points to node `0x7A`.

### 9.5 Error cases

| Input / condition | Reference implementation result |
| --- | --- |
| `AF 20 00` at the end of a transfer | Incomplete command: wait for the next transfer |
| `AF 68 00 00 00 02 F8 00` at the end of a transfer | Incomplete command: wait for the next transfer |
| `AF 7F` | Unknown opcode: report it and drop the rest of the transfer |
| `AF 78 ...` before any table load | Compressed write without a table: report it and drop the rest of the transfer |
| Table load with length below 16 or above 4096 | Invalid table: report it and drop the rest of the transfer |
| Table load with a jump at or beyond the node count | Invalid table: report it and drop the rest of the transfer |
| Descriptor with record length larger than remaining bytes | Truncated capability payload |

// Complete H0-2 MinisysSoC (Frozen SPEC v1.1 §2 & §3):
// - Locked 64K/16w L1I + 64K/16w L1D @ MIG ui_clk (withByteEnableRam, non-coherent)
// - TileLink internal fabric with TransferFilter Default Error Slaves
// - 512 MiB DDR3 (0x8000_0000..0x9FFF_FFFF) exported as 64-bit AXI4 via fabric.Axi4Bridge
// - 64-bit TilelinkClintFiber (0x0200_0000, 64 KiB, mtime_hz = cpuHz)
// - TilelinkPlicFiber (0x0C00_0000, 4 MiB, IRQ 1 = UART, IRQ 2 = ETH)
// - UART 16550 (0x1000_0000, 4 KiB, IRQ 1)
// - Ethernet MTU 1500 subsystem eth_minisys_top (0x1001_0000, 64 KiB, IRQ 2)
// - SysCtrl CSR (0x1002_0000, 4 KiB: MAGIC, CPU_HZ, MTIME_HZ, STATUS, LED[23:0])
package naxriscv

import spinal.core._
import spinal.core.fiber._
import spinal.lib._
import spinal.lib.bus.amba4.axi.{Axi4, Axi4SpecRenamer}
import spinal.lib.bus.misc.SizeMapping
import spinal.lib.bus.tilelink
import spinal.lib.bus.tilelink._
import spinal.lib.bus.tilelink.fabric._
import spinal.lib.misc.{InterruptNode, TilelinkClintFiber}
import spinal.lib.misc.plic.TilelinkPlicFiber
import spinal.lib.system.tag.{MemoryEndpoint, PMA}
import naxriscv.compatibility._
import naxriscv.execute._
import naxriscv.fetch.FetchCachePlugin
import naxriscv.lsu.DataCachePlugin
import naxriscv.platform.TilelinkNaxRiscvFiber
import naxriscv.utilities._

class Uart16550BlackBox(defaultDiv: Int = 54) extends BlackBox {
  setDefinitionName("uart16550")
  addGeneric("DEFAULT_DIV", defaultDiv)
  val io = new Bundle {
    val clk       = in Bool()
    val reset     = in Bool()
    val reg_valid = in Bool()
    val reg_write = in Bool()
    val reg_addr  = in UInt(3 bits)
    val reg_wdata = in Bits(8 bits)
    val reg_rdata = out Bits(8 bits)
    val irq       = out Bool()
    val txd       = out Bool()
    val rxd       = in Bool()
  }
  noIoPrefix()
  mapCurrentClockDomain(clock = io.clk, reset = io.reset)
}

class EthMinisysTopBlackBox(mdioClkDiv: Int = 200) extends BlackBox {
  setDefinitionName("eth_minisys_top")
  addGeneric("MDIO_CLK_DIV", mdioClkDiv)
  val io = new Bundle {
    val cpu_clk         = in Bool()
    val cpu_reset       = in Bool()
    val mmio_valid      = in Bool()
    val mmio_write      = in Bool()
    val mmio_addr       = in UInt(16 bits)
    val mmio_wdata      = in Bits(64 bits)
    val mmio_wmask      = in Bits(8 bits)
    val mmio_rdata      = out Bits(64 bits)
    val mmio_rvalid     = out Bool()
    val irq             = out Bool()
    val eth_clk         = in Bool()
    val eth_async_reset = in Bool()
    val rmii_tx_en      = out Bool()
    val rmii_txd        = out Bits(2 bits)
    val rmii_crs_dv     = in Bool()
    val rmii_rxd        = in Bits(2 bits)
    val rmii_rx_er      = in Bool()
    val mdc             = out Bool()
    val mdio_o          = out Bool()
    val mdio_t          = out Bool()
    val mdio_i          = in Bool()
  }
  noIoPrefix()
  mapCurrentClockDomain(clock = io.cpu_clk, reset = io.cpu_reset)
}

class MinisysSoC(
  val cpuHz: Long,
  val l1iBytes: Int = 65536,
  val l1iWays: Int = 16,
  val l1dBytes: Int = 65536,
  val l1dWays: Int = 16
) extends Component {
  // P0 VIPT safety invariant (Frozen SPEC v1.1 §2.1)
  require(l1iBytes % l1iWays == 0 && (l1iBytes / l1iWays) <= 4096, "L1I VIPT aliasing hazard")
  require(l1dBytes % l1dWays == 0 && (l1dBytes / l1dWays) <= 4096, "L1D VIPT aliasing hazard")

  val io = new Bundle {
    // UART pins
    val uart_txd = out Bool()
    val uart_rxd = in Bool()

    // SysCtrl status inputs & 24-bit board LED outputs
    val sys_status = in Bits(8 bits)
    val led        = out Bits(24 bits)

    // Ethernet 50 MHz RMII + MDIO external pins (SMSC LAN8720A, Bank 16)
    val eth_clk         = in Bool()
    val eth_async_reset = in Bool()
    val rmii_tx_en      = out Bool()
    val rmii_txd        = out Bits(2 bits)
    val rmii_crs_dv     = in Bool()
    val rmii_rxd        = in Bits(2 bits)
    val rmii_rx_er      = in Bool()
    val mdc             = out Bool()
    val mdio_o          = out Bool()
    val mdio_t          = out Bool()
    val mdio_i          = in Bool()
  }

  def buildCorePlugins() = {
    val generated = MinisysGeneratedConfig
    val ddrRange: UInt => Bool = a => a(31 downto 29) === 4
    val ioRegion: UInt => Bool = a =>
      (a(31 downto 16) === 0x0200) ||
      (a(31 downto 26) === 0x03) ||
      (a(31 downto 20) === 0x100)

    val ps = Config.plugins(
      resetVector = generated.resetVector,
      xlen = 64, hartId = 0, withRdTime = true,
      withMmu = true, withSupervisor = true, withUser = true,
      withFloat = true, withDouble = true, withRvc = true,
      aluCount = generated.aluCount, decodeCount = generated.decodeCount,
      robSize = generated.robSize,
      lqSize = generated.lqSize, sqSize = generated.sqSize,
      dispatchSlots = generated.dispatchSlots,
      withDistributedRam = generated.withDistributedRam,
      withCoherency = generated.withCoherency,
      withCommitDebugFilter = false,
      memRange = ddrRange,
      fetchRange = ddrRange,
      ioRange = ioRegion
    )

    for (id <- Seq("ALU0", "ALU1")) {
      ps += new NaxZbaPlugin(id)
      ps += new NaxZbbPlugin(id, withDeepOps = false, withMinMax = true)
      ps += new NaxZbsPlugin(id)
      ps += new NaxZicondPlugin(id)
    }
    ps += new NaxZbbSlowPlugin("EU0", writebackAt = 2, withMinMax = false)
    if (generated.withAotLookup) ps += new NaxAotLookupPlugin("EU0", writebackAt = 2)

    ps.foreach {
      case p: FetchCachePlugin =>
        p.cacheSize   = l1iBytes
        p.wayCount    = l1iWays
      case p: DataCachePlugin =>
        p.cacheSize         = l1dBytes
        p.wayCount          = l1dWays
        p.withByteEnableRam = true
        p.pipeWaysWrite     = generated.pipeWaysWrite
      case _ =>
    }
    ps
  }

  // 1. CPU Core on TileLink
  val cpu = new TilelinkNaxRiscvFiber(buildCorePlugins())
  cpu.iBus.setDownConnection(a = StreamPipe.HALF, d = StreamPipe.M2S)
  cpu.dBus.setDownConnection(a = StreamPipe.HALF, d = StreamPipe.M2S)
  cpu.pBus.setDownConnection(a = StreamPipe.HALF, d = StreamPipe.HALF)

  // 2. Main DDR3 Path: TransferFilter (default error slave) -> Axi4Bridge (64-bit AXI4)
  val memFilter = new fabric.TransferFilter()
  memFilter.up << List(cpu.iBus, cpu.dBus)

  val ddrBridge = new fabric.Axi4Bridge()
  ddrBridge.up.forceDataWidth(64)
  ddrBridge.up at SizeMapping(0x80000000L, 0x20000000L) of memFilter.down
  ddrBridge.down.addTag(PMA.MAIN)
  ddrBridge.down.addTag(PMA.EXECUTABLE)
  ddrBridge.down.addTag(new MemoryEndpoint {
    override def mapping = SizeMapping(0L, 0x20000000L)
  })

  val ddrExport = Fiber build new Area {
    val ddr = master(cloneOf(ddrBridge.down.get)).setName("m_axi_ddr")
    ddr << ddrBridge.down.get
    Axi4SpecRenamer(ddr)
  }

  // 3. Peripheral IO Path: TransferFilter (default error slave for unmapped IO)
  val ioFilter = new fabric.TransferFilter()
  ioFilter.up << cpu.pBus

  val ioBus = Node()
  ioBus << ioFilter.down
  ioBus.setDownConnection(a = StreamPipe.HALF, d = StreamPipe.HALF)

  // 3a. 64-bit CLINT @ 0x0200_0000 (64 KiB)
  val clint = new TilelinkClintFiber(dataWidth = 64, timeFrequencyHz = cpuHz)
  clint.node at SizeMapping(0x02000000L, 0x00010000L) of ioBus
  cpu.bind(clint)

  // 3b. PLIC @ 0x0C00_0000 (4 MiB, IRQ 1 = UART, IRQ 2 = ETH)
  val plic = new TilelinkPlicFiber()
  plic.node at SizeMapping(0x0C000000L, 0x00400000L) of ioBus
  cpu.bind(plic)

  val uartIrqNode = InterruptNode.master()
  val ethIrqNode  = InterruptNode.master()
  plic.mapUpInterrupt(1, uartIrqNode)
  plic.mapUpInterrupt(2, ethIrqNode)

  // 3c. UART 16550 @ 0x1000_0000 (4 KiB, 1-byte register access on 32-bit TileLink)
  val uartSlave = new Area {
    val node = Node.slave()
    node at SizeMapping(0x10000000L, 0x00001000L) of ioBus
    val thread = Fiber build new Area {
      val proposed = node.m2s.proposed
      node.m2s.supported.load(proposed.copy(
        addressWidth = 12,
        dataWidth    = 32,
        transfers    = proposed.transfers.intersect(M2sTransfers(
          get        = SizeRange.upTo(4),
          putFull    = SizeRange.upTo(4),
          putPartial = SizeRange.upTo(4)
        ))
      ))
      node.s2m.none()

      val bus  = node.bus
      val uart = new Uart16550BlackBox(defaultDiv = ((cpuHz + 8L * 115200L) / (16L * 115200L)).toInt)
      io.uart_txd     := uart.io.txd
      uart.io.rxd     := io.uart_rxd
      uartIrqNode.flag := uart.io.irq

      val rspValid  = RegInit(False)
      val rspOpcode = Reg(tilelink.Opcode.D())
      val rspSource = Reg(bus.p.source)
      val rspSize   = Reg(bus.p.size)
      val rspData   = Reg(Bits(32 bits)) init(0)

      bus.a.ready := !rspValid || bus.d.ready

      val isWrite = bus.a.opcode === Opcode.A.PUT_FULL_DATA || bus.a.opcode === Opcode.A.PUT_PARTIAL_DATA
      val laneSel = bus.a.address(1 downto 0)
      val wByte   = bus.a.data.subdivideIn(8 bits)(laneSel)

      uart.io.reg_valid := bus.a.fire
      uart.io.reg_write := isWrite
      uart.io.reg_addr  := bus.a.address(2 downto 0)
      uart.io.reg_wdata := wByte

      when(bus.d.fire) { rspValid := False }
      when(bus.a.fire) {
        rspValid  := True
        rspOpcode := isWrite ? Opcode.D.ACCESS_ACK | Opcode.D.ACCESS_ACK_DATA
        rspSource := bus.a.source
        rspSize   := bus.a.size
        rspData   := uart.io.reg_rdata ## uart.io.reg_rdata ## uart.io.reg_rdata ## uart.io.reg_rdata
      }

      bus.d.valid   := rspValid
      bus.d.opcode  := rspOpcode
      bus.d.param   := 0
      bus.d.source  := rspSource
      bus.d.size    := rspSize
      bus.d.denied  := False
      bus.d.corrupt := False
      bus.d.data    := rspData
    }
  }

  // 3d. Ethernet MTU 1500 Subsystem @ 0x1001_0000 (64 KiB, native 64-bit TileLink)
  val ethSlave = new Area {
    val node = Node.slave()
    node at SizeMapping(0x10010000L, 0x00010000L) of ioBus
    val thread = Fiber build new Area {
      val proposed = node.m2s.proposed
      node.m2s.supported.load(proposed.copy(
        addressWidth = 16,
        dataWidth    = 64,
        transfers    = proposed.transfers.intersect(M2sTransfers(
          get        = SizeRange.upTo(8),
          putFull    = SizeRange.upTo(8),
          putPartial = SizeRange.upTo(8)
        ))
      ))
      node.s2m.none()

      val bus = node.bus
      val eth = new EthMinisysTopBlackBox(mdioClkDiv = 200)
      eth.io.eth_clk         := io.eth_clk
      eth.io.eth_async_reset := io.eth_async_reset
      io.rmii_tx_en          := eth.io.rmii_tx_en
      io.rmii_txd            := eth.io.rmii_txd
      eth.io.rmii_crs_dv     := io.rmii_crs_dv
      eth.io.rmii_rxd        := io.rmii_rxd
      eth.io.rmii_rx_er      := io.rmii_rx_er
      io.mdc                 := eth.io.mdc
      io.mdio_o              := eth.io.mdio_o
      io.mdio_t              := eth.io.mdio_t
      eth.io.mdio_i          := io.mdio_i
      ethIrqNode.flag             := eth.io.irq

      // 1-cycle synchronous pipeline matching eth_minisys_top read latency
      val rspValid  = RegInit(False)
      val rspIsRead = RegInit(False)
      val rspSource = Reg(bus.p.source)
      val rspSize   = Reg(bus.p.size)
      val holdValid = RegInit(False)
      val holdData  = Reg(Bits(64 bits)) init(0)

      bus.a.ready := !rspValid || bus.d.ready

      val isWrite = bus.a.opcode === Opcode.A.PUT_FULL_DATA || bus.a.opcode === Opcode.A.PUT_PARTIAL_DATA
      eth.io.mmio_valid := bus.a.fire
      eth.io.mmio_write := isWrite
      eth.io.mmio_addr  := bus.a.address(15 downto 0)
      eth.io.mmio_wdata := bus.a.data
      eth.io.mmio_wmask := bus.a.mask

      when(rspValid && !bus.d.ready && !holdValid && rspIsRead) {
        holdValid := True
        holdData  := eth.io.mmio_rdata
      }
      when(bus.d.fire) {
        rspValid  := False
        holdValid := False
      }
      when(bus.a.fire) {
        rspValid  := True
        rspIsRead := !isWrite
        rspSource := bus.a.source
        rspSize   := bus.a.size
        holdValid := False
      }

      bus.d.valid   := rspValid
      bus.d.opcode  := rspIsRead ? Opcode.D.ACCESS_ACK_DATA | Opcode.D.ACCESS_ACK
      bus.d.param   := 0
      bus.d.source  := rspSource
      bus.d.size    := rspSize
      bus.d.denied  := False
      bus.d.corrupt := False
      bus.d.data    := holdValid ? holdData | eth.io.mmio_rdata
    }
  }

  // 3e. SysCtrl CSR @ 0x1002_0000 (4 KiB, Frozen SPEC v1.1 §2.3)
  val sysctrl = new Area {
    val node = Node.slave()
    node at SizeMapping(0x10020000L, 0x00001000L) of ioBus
    val thread = Fiber build new Area {
      node.m2s.supported.load(tilelink.SlaveFactory.getSupported(
        addressWidth = 12,
        dataWidth    = 32,
        allowBurst   = false,
        proposed     = node.m2s.proposed
      ))
      node.s2m.none()

      val factory = new tilelink.SlaveFactory(node.bus, false)
      val ledReg  = Reg(Bits(24 bits)) init(0)
      io.led := ledReg

      factory.read(B(0x46464631L, 32 bits), 0x00) // "FFF1"
      factory.read(U(cpuHz, 32 bits),       0x04) // CPU_HZ
      factory.read(U(cpuHz, 32 bits),       0x08) // MTIME_HZ
      factory.read(io.sys_status.resized,   0x0C) // STATUS[7:0]
      factory.readAndWrite(ledReg,          0x10) // LED[23:0]
    }
  }
}

object MinisysSoCGen extends App {
  require(args.length >= 2, "usage: MinisysSoCGen <output-directory> <cpu-hz> [--l1i-kb N] [--l1i-ways N] [--l1d-kb N] [--l1d-ways N]")

  val outDir = args(0)
  val generated = MinisysGeneratedConfig
  var l1iBytes = generated.l1iBytes
  var l1iWays  = generated.l1iWays
  var l1dBytes = generated.l1dBytes
  var l1dWays  = generated.l1dWays

  val clockHz = args(1).toLong
  var idx = 2
  while (idx < args.length) {
    args(idx) match {
      case "--l1i-kb"   => l1iBytes = args(idx + 1).toInt * 1024; idx += 2
      case "--l1i-ways" => l1iWays  = args(idx + 1).toInt;        idx += 2
      case "--l1d-kb"   => l1dBytes = args(idx + 1).toInt * 1024; idx += 2
      case "--l1d-ways" => l1dWays  = args(idx + 1).toInt;        idx += 2
      case other => throw new IllegalArgumentException(s"unknown argument: $other")
    }
  }

  LutInputs.set(6)
  val cfg = SpinalConfig(targetDirectory = outDir, inlineRom = true)
  cfg.addTransformationPhase(new MemReadDuringWriteHazardPhase)
  cfg.addTransformationPhase(new MemReadDuringWritePatcherPhase)
  cfg.addTransformationPhase(new MultiPortWritesSymplifier)
  cfg.generateVerilog(new MinisysSoC(
    cpuHz    = clockHz,
    l1iBytes = l1iBytes,
    l1iWays  = l1iWays,
    l1dBytes = l1dBytes,
    l1dWays  = l1dWays
  ))
}

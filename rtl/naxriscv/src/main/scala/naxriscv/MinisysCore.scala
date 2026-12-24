// Single-core elaboration target for Minisys IV3.2 (XC7A100T).
// The SoC wrapper supplies clocks, MIG DDR3, TileLink peripherals, and spi_autoboot.
package naxriscv

import spinal.core._
import naxriscv.compatibility._
import naxriscv.utilities._
import naxriscv.execute._
import naxriscv.fetch.FetchCachePlugin
import naxriscv.lsu.DataCachePlugin

object MinisysCore extends App {
  require(args.length >= 1, "usage: MinisysCore <output-directory> [--l1i-kb N] [--l1i-ways N] [--l1d-kb N] [--l1d-ways N] [--no-byte-enable-ram] [--rf-write-pipe]")

  val outDir = args(0)
  val generated = MinisysGeneratedConfig
  var l1iBytes = generated.l1iBytes
  var l1iWays  = generated.l1iWays
  var l1dBytes = generated.l1dBytes
  var l1dWays  = generated.l1dWays
  var withByteEnableRam = true
  var withRfWritePipe = false

  var idx = 1
  while (idx < args.length) {
    args(idx) match {
      case "--l1i-kb"            => l1iBytes = args(idx + 1).toInt * 1024; idx += 2
      case "--l1i-ways"          => l1iWays  = args(idx + 1).toInt;        idx += 2
      case "--l1d-kb"            => l1dBytes = args(idx + 1).toInt * 1024; idx += 2
      case "--l1d-ways"          => l1dWays  = args(idx + 1).toInt;        idx += 2
      case "--no-byte-enable-ram" => withByteEnableRam = false;            idx += 1
      case "--rf-write-pipe"     => withRfWritePipe = true;                idx += 1
      case other => throw new IllegalArgumentException(s"unknown argument: $other")
    }
  }

  // P0 VIPT safety invariant: waySize must not exceed the 4 KiB Sv39 page size.
  require(l1iBytes % l1iWays == 0 && (l1iBytes / l1iWays) <= 4096,
    s"L1I VIPT aliasing hazard: l1iBytes=$l1iBytes / l1iWays=$l1iWays > 4096")
  require(l1dBytes % l1dWays == 0 && (l1dBytes / l1dWays) <= 4096,
    s"L1D VIPT aliasing hazard: l1dBytes=$l1dBytes / l1dWays=$l1dWays > 4096")

  LutInputs.set(6)

  def plugins = {
    // PMA ranges per Frozen SPEC v1.1 §2.3:
    //   DDR3 Main RAM : 0x8000_0000 .. 0x9FFF_FFFF (512 MiB)
    //   fetchRange    : strictly Main RAM (blocks speculative fetch into CLINT/PLIC/IO)
    //   ioRange       : CLINT (0x0200_xxxx) | PLIC (0x0Cxx_xxxx) | Peripherals (0x100x_xxxx)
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
        p.cacheSize = l1iBytes
        p.wayCount  = l1iWays
      case p: DataCachePlugin =>
        p.cacheSize         = l1dBytes
        p.wayCount          = l1dWays
        p.withByteEnableRam = withByteEnableRam
        p.pipeWaysWrite     = generated.pipeWaysWrite // asynchronous distributed tags
      case p: naxriscv.misc.RegFilePlugin if withRfWritePipe =>
        p.writePipelined = true
      case _ =>
    }
    ps
  }

  val cfg = SpinalConfig(targetDirectory = outDir, inlineRom = true)
  cfg.addTransformationPhase(new MemReadDuringWriteHazardPhase)
  cfg.addTransformationPhase(new MemReadDuringWritePatcherPhase)
  cfg.addTransformationPhase(new MultiPortWritesSymplifier)
  cfg.generateVerilog(new NaxRiscv(plugins))
}

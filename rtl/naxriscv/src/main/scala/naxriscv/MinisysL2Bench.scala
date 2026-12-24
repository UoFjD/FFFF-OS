// Standalone OOC benchmark target for SpinalHDL TileLink L2 Cache (128 KiB evaluation on XC7A100T).
package naxriscv

import spinal.core._
import spinal.lib.bus.misc.SizeMapping
import spinal.lib.bus.tilelink._
import spinal.lib.bus.tilelink.coherent.{Cache, CacheParam}

object MinisysL2Bench extends App {
  require(args.length >= 1, "usage: MinisysL2Bench <output-directory> [--kb 128] [--ways 4]")

  val outDir = args(0)
  var cacheKb   = 128
  var cacheWays = 4

  var idx = 1
  while (idx < args.length) {
    args(idx) match {
      case "--kb"   => cacheKb   = args(idx + 1).toInt; idx += 2
      case "--ways" => cacheWays = args(idx + 1).toInt; idx += 2
      case other    => throw new IllegalArgumentException(s"unknown argument: $other")
    }
  }

  LutInputs.set(6)

  val blockSize        = 64
  val generalSlotCount = 8

  class NamedTag(n: String) extends Nameable { setName(n) }
  val coreTag = new NamedTag("minisys_core")
  val l2Tag   = new NamedTag("l2")

  val upM2s = M2sParameters(
    addressWidth = 32,
    dataWidth    = 64,
    masters = List(
      M2sAgent(
        name = coreTag,
        mapping = List(
          M2sSource(
            id = SizeMapping(0, 4),
            emits = M2sTransfers(
              get        = SizeRange.upTo(blockSize),
              putFull    = SizeRange.upTo(blockSize),
              putPartial = SizeRange.upTo(blockSize),
              acquireT   = SizeRange(blockSize),
              acquireB   = SizeRange(blockSize)
            )
          )
        )
      )
    )
  )

  val unp = NodeParameters(
    m = upM2s,
    s = Cache.upS2m(l2Tag, blockSize = blockSize, generalSlotCount = generalSlotCount)
  )

  val param = CacheParam(
    unp              = unp,
    downPendingMax   = 4,
    cacheWays        = cacheWays,
    cacheBytes       = cacheKb * 1024,
    blockSize        = blockSize,
    cacheBanks       = 1,
    probeCount       = 4,
    aBufferCount     = 4,
    generalSlotCount = generalSlotCount,
    coherentRegion   = a => a(31 downto 29) === 4,
    allocateOnMiss   = (_, _, addr, _) => addr(31 downto 29) === 4
  )

  val cfg = SpinalConfig(targetDirectory = outDir, inlineRom = true)
  cfg.generateVerilog(new Cache(param).setDefinitionName("MinisysL2Cache"))
}

package naxriscv.platform.tilelinkdemo

import naxriscv.lsu.DataCachePlugin
import naxriscv.platform.{RvlsBackend, TilelinkNaxRiscvFiber}
import riscv.model.Model
import spinal.core._
import spinal.core.fiber._
import spinal.lib.StreamPipe
import spinal.lib.bus.misc.{OrMapping, SizeMapping}
import spinal.lib.bus.tilelink
import spinal.lib.bus.tilelink._
import spinal.lib.bus.tilelink.coherent.{CacheFiber, HubFiber}
import spinal.lib.bus.tilelink.fabric.Node
import spinal.lib.misc.TilelinkClintFiber
import spinal.lib.misc.plic.TilelinkPlicFiber
import spinal.lib.system.tag.PMA

// SocDemo is a little SoC made only for simulation purposes.
class SocDemo(cpuCount : Int,
              withL2 : Boolean = true,
              asic : Boolean = false,
              xlen : Int = 32,
              withRvc: Boolean = true,
              withFloat: Boolean = true,
              withDouble: Boolean = false
             ) extends Component {
  // Create a few NaxRiscv cpu
def replayPlugins(hartId:Int, asic:Boolean, xlen:Int, withRvc:Boolean, withFloat:Boolean, withDouble:Boolean) = {
 val p=naxriscv.Config.plugins(hartId=hartId,sideChannels=false,xlen=xlen,withRdTime=true,
 ioRange=a => (a(31 downto 28) === 0x1) || (a(31 downto 16) === 0x0200),
 aluCount=2,decodeCount=2,withRvc=withRvc,withDebug=false,withEmbeddedJtagTap=false,debugTriggers=4,
 withFloat=withFloat,withDouble=withDouble,withSupervisor=true,withUser=true,
 lqSize=16,sqSize=16,dispatchSlots=32,robSize=64,asic=false,withDistributedRam=false,withCoherency=true)
 p.foreach {
 case q:naxriscv.fetch.FetchCachePlugin => q.cacheSize=32768;q.wayCount=8
 case q:naxriscv.lsu.DataCachePlugin => q.cacheSize=32768;q.wayCount=8;q.refillCount=4;q.writebackCount=4
 case q:naxriscv.prediction.BtbPlugin => q.entries=1024;q.learnTakenOnly=true
 case q:naxriscv.prediction.GSharePlugin => q.memBytes=4096
 case q:naxriscv.prediction.DecoderPredictionPlugin => q.rasDepth=32
 case q:naxriscv.misc.PerformanceCounterPlugin => q.withCounterControls=true
 case _ =>
 }
 for(id <- List("ALU0","ALU1")) {
 p += new naxriscv.execute.NaxZbaPlugin(id)
 p += new naxriscv.execute.NaxZbbPlugin(id)
 p += new naxriscv.execute.NaxZbsPlugin(id)
 p += new naxriscv.execute.NaxZicondPlugin(id)
 }
 p += new naxriscv.misc.V2TelemetryPlugin
 p
}
val naxes = for(hartId <- 0 until cpuCount) yield
  new TilelinkNaxRiscvFiber(
    replayPlugins(
      hartId,
      asic = asic,
      xlen = xlen,
      withRvc = withRvc,
      withFloat = withFloat,
      withDouble = withDouble
    )
  )

  for(cpu<-naxes) {
    cpu.dBus.setDownConnection(a=StreamPipe.HALF,b=StreamPipe.HALF,c=StreamPipe.FULL,d=StreamPipe.M2S,e=StreamPipe.HALF)
    cpu.iBus.setDownConnection(a=StreamPipe.HALF,d=StreamPipe.M2S)
    cpu.pBus.setDownConnection(a=StreamPipe.HALF,d=StreamPipe.HALF)
  }
  // As NaxRiscv may emit memory request to some unmapped memory space, we need to catch those with TransactionFilter
  val memFilter, ioFilter = new fabric.TransferFilter()
  for(nax <- naxes) {
    memFilter.up << List(nax.iBus, nax.dBus)
    ioFilter.up << List(nax.pBus)
  }

  // Handle memory coherency
  var nonCoherent: Node = null

  val noL2 = !withL2 generate new Area {
    val hub = new HubFiber()
    hub.up << memFilter.down
    nonCoherent = hub.down
  }

  val l2 = withL2 generate new Area {
    val cache = new CacheFiber()
    cache.parameter.cacheWays = 4
    cache.parameter.cacheBytes = 512 * 1024
    cache.up << memFilter.down
    cache.up.setUpConnection(a=StreamPipe.FULL,c=StreamPipe.FULL,d=StreamPipe.S2M)
    cache.down.setDownConnection(d=StreamPipe.S2M);cache.down.forceDataWidth(64)
    nonCoherent = cache.down
  }

  // Create a tilelink memory bus which will get out of the SoC to connect the main memory
  val mem = new tilelink.fabric.SlaveBusAny()
  mem.node at SizeMapping(0x80000000l, 0x80000000l) of nonCoherent
  mem.node.addTag(PMA.MAIN)
  mem.node.addTag(PMA.EXECUTABLE)

  // Handle all the IO / Peripheral things
  val peripheral = new Area {
    val bus = Node()
    bus at (0x10000000l, 0x10000000l)  of (ioFilter.down)

    val clint = new TilelinkClintFiber()
    clint.node at 0x10000 of bus

    val plic = new TilelinkPlicFiber()
    plic.node at 0xC00000l of bus

    for(nax <- naxes) {
      nax.bind(clint)
      nax.bind(plic)
    }

    val emulated = new tilelink.fabric.SlaveBus(
      M2sSupport(
        addressWidth = 28,
        dataWidth = 32,
        transfers = M2sTransfers(
          get = SizeRange(4),
          putFull = SizeRange(4)
        )
      )
    )
    emulated.node at(OrMapping(List(SizeMapping(0, 0x1000), SizeMapping(0xF000000l, 0x1000000l)))) of bus

    val custom = Fiber build new Area{
      val mei,sei = in Bool()
      naxes.foreach{ hart =>
        hart.thread.get
        hart.getIntMachineExternal() setWhen mei
        hart.getIntSupervisorExternal() setWhen sei
      }
    }
  }
}

object SocDemo extends App{
  SpinalVerilog(new SocDemo(2))
}

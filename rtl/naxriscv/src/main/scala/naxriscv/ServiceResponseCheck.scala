package naxriscv
import spinal.core._
import spinal.core.sim._
import spinal.lib._
import spinal.lib.bus.misc.SizeMapping
import spinal.lib.bus.tilelink._
import spinal.lib.bus.tilelink.fabric._
import spinal.lib.bus.tilelink.fabric.sim.TilelinkTester
import spinal.lib.bus.tilelink.coherent.{CacheFiber,DirectoryGen}
import spinal.lib.system.tag.PMA

// Reuses existing TilelinkTester protocol, data and multi-master coherence checks.
// Same CacheFiber and pipeline settings as the accepted coherent L2 configuration; no CPU or DDR model.
object ServiceResponseCheck extends App {
 val root=args(0);val bytes=args(1).toInt
 require(bytes==512*1024 || bytes==1024*1024)
 class CacheTop extends Component {
   val upstream=DirectoryGen.basicConfig(cacheBytes=bytes,cacheWays=4,masterPerChannel=2).unp.m
   val agents: Seq[MasterBus]=(0 until 2).map{i=>
     val agentParam: M2sAgent=upstream.masters(i)
     new MasterBus(upstream.copy(masters=List(agentParam)))
   }
   val l2=new CacheFiber()
   l2.parameter.cacheWays=4;l2.parameter.cacheBytes=bytes
   l2.up << agents.map(_.node)
   l2.up.setUpConnection(a=StreamPipe.FULL,c=StreamPipe.FULL,d=StreamPipe.S2M)
   l2.down.setDownConnection(d=StreamPipe.S2M);l2.down.forceDataWidth(64)
   val memory=new SlaveBusAny()
   memory.node at SizeMapping(0x80000000L,0x400000L) of l2.down
   memory.node.addTag(PMA.MAIN);memory.node.addTag(PMA.EXECUTABLE)
 }
 val config=SimConfig.allOptimisation.workspacePath(root+"/simWorkspace").workspaceName("ServiceResponse"+bytes)
   .withConfig(SpinalConfig(defaultConfigForClockDomains=ClockDomainConfig(resetKind=ASYNC)).includeSimulation)
 val tester=new TilelinkTester(new CacheTop,config)
 tester.testAll()
 tester.doSim("same_set_dirty_replacement"){ tb =>
   val writers=tb.mastersStuff.map(_.agent)
   val src=tb.masterSpecs.map(_.bus.p.node.m.masters.head.mapping.head.id.randomPick().toInt)
   val expected=scala.collection.mutable.Map[Long,Array[Byte]]()
   // Eight conflicting lines in one four-way set force dirty L2 eviction/writeback.
   for(i <- 0 until 8){
     val address=0x80000000L+i.toLong*(bytes/4)
     val block=writers(0).acquireBlock(src(0),Param.Grow.NtoT,address,64)
     block.makeDataDirty()
     expected(address)=block.data.clone()
     writers(0).releaseAuto(src(0),Param.Cap.toN,block)
   }
   for(round <- 0 until 2; i <- 0 until 8){
     val address=0x80000000L+i.toLong*(bytes/4)
     val got=writers(1).get(src(1),address,64)
     assert(got.data.sameElements(expected(address)),"Dirty replacement lost data")
   }
   tb.waitCheckers()
 }
 tester.checkErrors()
 println("SERVICE_RESPONSE_COHERENCE_PASS bytes="+bytes+" coherent_masters=2 ways=4 line_bytes=64")
}

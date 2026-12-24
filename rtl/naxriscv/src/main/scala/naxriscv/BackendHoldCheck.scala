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
import java.io.PrintWriter
import scala.collection.mutable
object BackendHoldCheck extends App {
 val root=args(0);val pipe=args(1);val out=args(2);require(pipe=="FULL" || pipe=="S2M")
 class Top extends Component{
  val up=DirectoryGen.basicConfig(cacheBytes=512*1024,cacheWays=4,masterPerChannel=2).unp.m
  val agents:Seq[MasterBus]=(0 until 2).map(i=>new MasterBus(up.copy(masters=List(up.masters(i)))))
  val l2=new CacheFiber();l2.parameter.cacheWays=4;l2.parameter.cacheBytes=512*1024;l2.up << agents.map(_.node)
  l2.up.setUpConnection(a=StreamPipe.FULL,c=StreamPipe.FULL,d=if(pipe=="FULL")StreamPipe.FULL else StreamPipe.S2M)
  l2.down.setDownConnection(d=StreamPipe.S2M);l2.down.forceDataWidth(64)
  val memory=new SlaveBusAny();memory.node at SizeMapping(0x80000000L,0x400000L) of l2.down
  memory.node.addTag(PMA.MAIN);memory.node.addTag(PMA.EXECUTABLE)
  spinal.core.fiber.Fiber build{val c=l2.logic.cache;c.io.up.simPublic();c.gs.slots.foreach(x=>{x.valid.simPublic();x.pending.victimRead.simPublic();x.pending.victimWrite.simPublic()});c.readBackend.processStage.isValid.simPublic();c.readBackend.processStage.isReady.simPublic()}
 }
 val config=SimConfig.allOptimisation.workspacePath(root+"/simWorkspace").workspaceName("BackendHoldCheck"+pipe).withConfig(SpinalConfig(defaultConfigForClockDomains=ClockDomainConfig(resetKind=ASYNC)).includeSimulation)
 var top:Top=null;val tester=new TilelinkTester({top=new Top;top},config);tester.noStall=true
 for(pressure<-List(false,true))tester.doSim("dirty_"+pressure){tb=>
  val cd=tb.masterSpecs.head.cd;var cycles=0L;cd.onSamplings{cycles+=1}
  tb.slavesStuff.foreach(_.model.fixedDelayOnA=Some(3))
  val counts=mutable.Map[String,Long]().withDefaultValue(0L);val starts=mutable.Map[(Int,Int),Long]();val h=mutable.Map[(String,Long),Long]().withDefaultValue(0L)
  def stable(n:String,d:spinal.lib.Stream[ChannelD]):Unit={var held:Option[Vector[BigInt]]=None;val v=d.valid.simProxy();val r=d.ready.simProxy();val fields=d.payload.flatten
   cd.onSamplings{val data=if(v.toBoolean)fields.map(_.toBigInt).toVector else Vector.empty[BigInt];if(held.nonEmpty){assert(v.toBoolean,n+" withdrew D valid while held");assert(data==held.get,n+" changed held D payload");counts(n+"_held_payload_assertions")+=1};held=if(v.toBoolean && !r.toBoolean)Some(data)else None}
  }
  stable("core",top.l2.logic.cache.io.up.d);tb.masterSpecs.zipWithIndex.foreach{case(m,i)=>stable("m"+i,m.bus.d)}
  val victim=top.l2.logic.cache.gs.slots.map(x=>(x.valid.simProxy(),x.pending.victimRead.simProxy(),x.pending.victimWrite.simProxy()))
  val rbv=top.l2.logic.cache.readBackend.processStage.isValid.simProxy();val rbr=top.l2.logic.cache.readBackend.processStage.isReady.simProxy()
  cd.onSamplings{if(rbv.toBoolean && !rbr.toBoolean){counts("readBackend_output_held")+=1;if(victim.exists(x=>x._1.toBoolean && x._2.toBoolean))counts("held_with_pending_victimRead")+=1;if(victim.exists(x=>x._1.toBoolean && x._3.toBoolean))counts("held_with_pending_victimWrite")+=1}}
  val coreD=top.l2.logic.cache.io.up.d;val cv=coreD.valid.simProxy();val cr=coreD.ready.simProxy();var admitted=0L;var delivered=0L;var forcedHold=false
  cd.onSamplings{if(cv.toBoolean && cr.toBoolean){admitted+=1;counts("core_D_beats")+=1};if(cv.toBoolean && !cr.toBoolean)counts("core_D_valid_not_ready")+=1}
  for((m,i)<-tb.mastersStuff.zipWithIndex){m.agent.driver.driver.d.condition=()=> !forcedHold && (!pressure || cycles%96>=48)
   val bus=tb.masterSpecs(i).bus;val dv=bus.d.valid.simProxy();val dr=bus.d.ready.simProxy();val av=bus.a.valid.simProxy();val ar=bus.a.ready.simProxy();val as=bus.a.source.simProxy();val ds=bus.d.source.simProxy();val size=bus.d.size.simProxy();var prev=false;val beat=mutable.Map[Int,Int]().withDefaultValue(0)
   cd.onSamplings{val fire=dv.toBoolean && dr.toBoolean;if(dv.toBoolean  &&  !dr.toBoolean)counts("m"+i+"_D_valid_not_ready")+=1
    if(fire){delivered+=1;counts("m"+i+"_D_beats")+=1;if(prev)counts("m"+i+"_D_consecutive")+=1};prev=fire
    if(av.toBoolean && ar.toBoolean){starts((i,as.toInt))=cycles;beat(as.toInt)=0;counts("m"+i+"_A_requests")+=1}
    if(fire  &&  bus.d.opcode.toEnum.position!=4){val sid=ds.toInt;val b=beat(sid);if(starts.contains((i,sid))){if(b==0)h(("m"+i+"_A_to_first_D",cycles-starts((i,sid))))+=1;val data=bus.d.opcode.toEnum.position==1 || bus.d.opcode.toEnum.position==3;val n=if(data)1<<((size.toInt-3).max(0))else 1;if(b+1==n){h(("m"+i+"_A_to_last_D",cycles-starts((i,sid))))+=1;starts.remove((i,sid));beat.remove(sid)}else beat(sid)=b+1}}
   }
  }
  cd.onSamplings{assert(admitted>=delivered,"return path created a beat");counts("return_path_occupancy_"+(admitted-delivered))+=1}
  val writers=tb.mastersStuff.map(_.agent);val sourceIds=tb.masterSpecs.map {m=>val b=scala.collection.mutable.ArrayBuffer[Int]();m.bus.p.node.m.masters.head.mapping.head.id.foreach(x=>b+=x.toInt);b.toVector}
  val expected=mutable.Map[Long,Array[Byte]]();val begin=cycles
  // Eight lines per set, four sets: L2 four-way replacement and L1-style C releases.
  for(round<-0 until 2){
   val m=round%2;val jobs=(0 until 4).map(lane=>fork{
    for(k<-0 until 8){val i=lane*8+k;val address=0x80000000L+k.toLong*131072L+lane*64L
     val block=writers(m).acquireBlock(sourceIds(m)(lane),Param.Grow.NtoT,address,64)
     block.makeDataDirty();for(j<-block.data.indices)block.data(j)=((round*71+i*13+j)&255).toByte
     expected(address)=block.data.clone();writers(m).releaseAuto(sourceIds(m)(lane),Param.Cap.toN,block)
    }
   });jobs.foreach(_.join())
  }
  tb.waitCheckers()
  forcedHold=pressure
  val releaseHold=fork{if(pressure){cd.waitSampling(128);forcedHold=false}}
  val hot=fork{for(round<-0 until 16){val address=0x80000000L+7L*131072L;val got=writers(0).get(sourceIds(0)(0),address,64);assert(got.data.sameElements(expected(address)),"hot resident data")}}
  val evict=(1 until 4).map(lane=>fork{for(k<-8 until 16){val address=0x80000000L+k.toLong*131072L+lane*64L;val block=writers(1).acquireBlock(sourceIds(1)(lane-1),Param.Grow.NtoT,address,64);block.makeDataDirty();for(j<-block.data.indices)block.data(j)=((lane*57+k*19+j)&255).toByte;expected(address)=block.data.clone();writers(1).releaseAuto(sourceIds(1)(lane-1),Param.Cap.toN,block)}})
  hot.join();evict.foreach(_.join());releaseHold.join()
  for(lane<-1 until 4;k<-8 until 16){val address=0x80000000L+k.toLong*131072L+lane*64L;val got=writers(0).get(sourceIds(0)(0),address,64);assert(got.data.sameElements(expected(address)),"concurrent dirty victim data")}
  if(pressure){assert(counts("readBackend_output_held")>0,"fixture missed backend output stall");assert(counts("held_with_pending_victimRead")>0,"fixture missed backend/victimRead overlap");assert(counts("held_with_pending_victimWrite")>0,"fixture missed backend/victimWrite overlap")}
  tb.waitCheckers();val f=new PrintWriter(out+"/backend-hold-"+pipe+"-"+pressure+".tsv");f.println("kind\tmetric\tvalue\tcount");f.println(s"count\tcycles\t${cycles-begin}\t1");counts.toSeq.sorted.foreach{case(n,v)=>f.println(s"count\t$n\t$v\t1")};h.toSeq.sortBy(x=>(x._1._1,x._1._2)).foreach{case((n,d),v)=>f.println(s"hist\t$n\t$d\t$v")};f.close();println(s"BACKEND_HOLD_PASS pipe=$pipe pressure=$pressure cycles=${cycles-begin}")
 }
 tester.checkErrors()
}

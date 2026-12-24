package naxriscv.platform.tilelinkdemo
import spinal.core._
import spinal.core.sim._
import spinal.lib.bus.tilelink._
import naxriscv.lsu.DataCachePlugin
import naxriscv.lsu2.Lsu2Plugin
import scala.collection.mutable
import java.io.PrintWriter
object DirtyMeasurements {
 def expose(s:SocDemo):Unit={
  val dc=s.naxes.head.thread.core.framework.getService[DataCachePlugin].logic.cache
  dc.io.simPublic();dc.writeback.free.simPublic();dc.writeback.push.simPublic();dc.writeback.read.slotRead.simPublic();dc.refill.push.simPublic();dc.refill.free.simPublic()
  dc.writeback.slots.foreach(x=>{x.valid.simPublic();x.fire.simPublic();x.readCmdDone.simPublic();x.readRspDone.simPublic();x.victimBufferReady.simPublic();x.writeCmdDone.simPublic()})
  val ls=s.naxes.head.thread.core.framework.getService[Lsu2Plugin].logic
  ls.writeback.waitOn.refillSlot.simPublic();ls.writeback.waitOn.refillSlotAny.simPublic();ls.writeback.feed.doit.simPublic()
  dc.load.controlStage.isValid.simPublic();dc.load.ctrl.bankBusy.simPublic();dc.load.ctrl.waysHitHazard.simPublic();dc.load.ctrl.refillHit.simPublic()
  dc.store.controlStage.isValid.simPublic();dc.store.ctrl.bankBusy.simPublic();dc.store.ctrl.waysHitHazard.simPublic();dc.store.ctrl.refillHit.simPublic()
  s.l2.cache.logic.cache.io.up.simPublic();s.mem.node.bus.get.simPublic()
 }
}
class DirtyMeasurements(s:SocDemo,cd:ClockDomain,now:()=>Long,out:String) {
 private[this] val dc=s.naxes.head.thread.core.framework.getService[DataCachePlugin].logic.cache
 val counts=mutable.Map[String,Long]().withDefaultValue(0L)
 val hist=mutable.Map[(String,Long),Long]().withDefaultValue(0L)
 def inc(n:String,v:Long=1L):Unit={counts(n)+=v}
 def h(n:String,d:Long):Unit={assert(d>=0);hist((n,d))+=1}
 val wb=dc.writeback.slots.map(x=>(x.valid.simProxy(),x.fire.simProxy(),x.readCmdDone.simProxy(),x.readRspDone.simProxy(),x.victimBufferReady.simProxy(),x.writeCmdDone.simProxy()))
 val wbFree=dc.writeback.free.simProxy();val wbPush=dc.writeback.push.valid.simProxy()
 val rd=dc.writeback.read.slotRead;val rv=rd.valid.simProxy();val ri=rd.id.simProxy();val rl=rd.last.simProxy()
 val wc=dc.io.mem.write.cmd;val wv=wc.valid.simProxy();val wr=wc.ready.simProxy();val wi=wc.id.simProxy();val wl=wc.last.simProxy()
 val wa=dc.io.mem.write.rsp;val wav=wa.valid.simProxy();val wai=wa.id.simProxy()
 val load=dc.io.load;val lv=load.cmd.valid.simProxy();val lr=load.cmd.ready.simProxy();val lrv=load.rsp.valid.simProxy();val lredo=load.rsp.redo.simProxy()
 val store=dc.io.store;val sv=store.cmd.valid.simProxy();val sr=store.cmd.ready.simProxy();val srv=store.rsp.valid.simProxy();val sredo=store.rsp.redo.simProxy();val sgen=store.rsp.generationKo.simProxy();val pref=store.rsp.prefetch.simProxy()
 val waits={val ls=s.naxes.head.thread.core.framework.getService[Lsu2Plugin].logic;(ls.writeback.waitOn.refillSlot.simProxy(),ls.writeback.waitOn.refillSlotAny.simProxy(),ls.writeback.feed.doit.simProxy())};val waitMask=waits._1;val waitAny=waits._2;val feed=waits._3
 val guardReasons={val l=dc.load.ctrl;val t=dc.store.ctrl;val lv=dc.load.controlStage.isValid.simProxy();val sv=dc.store.controlStage.isValid.simProxy()
  Seq(("load_ctrl_bank_busy",lv,l.bankBusy.simProxy()),("load_ctrl_ways_hazard",lv,l.waysHitHazard.simProxy()),("load_ctrl_refill_hit",lv,l.refillHit.simProxy()),("store_ctrl_bank_busy",sv,t.bankBusy.simProxy()),("store_ctrl_ways_hazard",sv,t.waysHitHazard.simProxy()),("store_ctrl_refill_hit",sv,t.refillHit.simProxy()))
 }
 cd.onSamplings{guardReasons.foreach{case(n,v,b)=>if(v.toBoolean && b.toBoolean)inc(n)}}
 val alloc=Array.fill[Long](4)(-1);val cmdFirst=Array.fill[Long](4)(-1);val prev=Array.fill[Boolean](4)(false);var prevWait=false
 cd.onSamplings{
  inc("cycles");val active=wb.count(_._1.toBoolean);inc("wb_occupancy_"+active);if(active==4)inc("wb_full_cycles")
  val waiting=waitMask.toInt!=0 || waitAny.toBoolean;if(waiting)inc("committed_store_refill_wait_cycles");if(prevWait && !waiting)inc("committed_store_refill_wake_edges");prevWait=waiting
  if(feed.toBoolean)inc("committed_store_feed_doit_cycles")
  for(i<-wb.indices){val x=wb(i);if(x._1.toBoolean && !prev(i)){alloc(i)=now();cmdFirst(i)= -1;inc("wb_allocations")};if(x._2.toBoolean){inc("wb_releases");if(alloc(i)>=0)h("wb_alloc_to_release",now()-alloc(i))};prev(i)=x._1.toBoolean && !x._2.toBoolean}
  if(rv.toBoolean){val id=ri.toInt;inc("victim_read_beats");if(alloc(id)>=0){h(if(rl.toBoolean)"wb_alloc_to_victim_last" else "wb_alloc_to_victim_nonlast",now()-alloc(id))}}
  if(wv.toBoolean && !wr.toBoolean)inc("wb_cmd_valid_not_ready_cycles")
  if(wv.toBoolean && wr.toBoolean){val id=wi.toInt;inc("wb_cmd_beats");if(cmdFirst(id)<0){cmdFirst(id)=now();if(alloc(id)>=0)h("wb_alloc_to_cmd_first",now()-alloc(id))};if(wl.toBoolean){inc("wb_cmd_transactions");if(alloc(id)>=0)h("wb_alloc_to_cmd_last",now()-alloc(id))}}
  if(wav.toBoolean){val id=wai.toInt;inc("wb_acknowledgements");if(cmdFirst(id)>=0)h("wb_cmd_first_to_ack",now()-cmdFirst(id))}
  if(lv.toBoolean && lr.toBoolean)inc("cache_load_commands");if(lrv.toBoolean){inc("cache_load_responses");if(lredo.toBoolean)inc("cache_load_redo")}
  if(sv.toBoolean && sr.toBoolean)inc("cache_store_commands");if(srv.toBoolean && !sgen.toBoolean && !pref.toBoolean){inc("cache_store_nongeneration_responses");if(sredo.toBoolean)inc("cache_store_redo")}
 }
 def bus(n:String,b:Bus):Unit={val d=b.d;val v=d.valid.simProxy();val r=d.ready.simProxy();var previous=false
  cd.onSamplings{val fire=v.toBoolean && r.toBoolean;if(v.toBoolean && !r.toBoolean)inc(n+"_D_valid_not_ready");if(fire){inc(n+"_D_beats");if(previous)inc(n+"_D_consecutive_beats")};previous=fire}
 }
 bus("L2_up",s.l2.cache.logic.cache.io.up);bus("external",s.mem.node.bus)
 def dump(label:String,reset:Boolean=false):Unit={val f=new PrintWriter(out+"/dirty-"+label+".tsv");f.println("kind\tmetric\tvalue\tcount");counts.toSeq.sortBy(_._1).foreach{case(k,v)=>f.println(s"count\t$k\t$v\t1")};hist.toSeq.sortBy(x=>(x._1._1,x._1._2)).foreach{case((k,v),c)=>f.println(s"hist\t$k\t$v\t$c")};f.close();if(reset){counts.clear();hist.clear()}}
}

package naxriscv.platform.tilelinkdemo
import spinal.core._
import spinal.core.sim._
import spinal.lib.sim.SparseMemory
import java.io.PrintWriter
import scala.collection.mutable

// Local test adapter only: exact production RTL/FIFOs, synthetic Avalon service.
class ReplayBridgeBlackBox(path:String,vendor:String) extends BlackBox {
 setDefinitionName("tl_ddr_bridge")
 val io=new Bundle {
  val cpu_clk,afi_clk,reset,cal_init,cal_success,cal_fail,afi_reset_n,stop_req=in Bool()
  val ready_status,idle,fault=out Bool()
  val a_valid=in Bool();val a_ready=out Bool()
  val a_opcode,a_param,a_size=in Bits(3 bits);val a_source=in Bits(4 bits)
  val a_address=in Bits(31 bits);val a_mask=in Bits(8 bits);val a_data=in Bits(64 bits);val a_corrupt=in Bool()
  val d_valid=out Bool();val d_ready=in Bool()
  val d_opcode,d_param,d_size=out Bits(3 bits);val d_source=out Bits(4 bits)
  val d_data=out Bits(64 bits);val d_denied,d_corrupt=out Bool()
  val avl_read,avl_write,avl_beginbursttransfer=out Bool()
  val avl_address=out UInt(26 bits);val avl_burstcount=out UInt(5 bits)
  val avl_writedata=out Bits(512 bits);val avl_byteenable=out Bits(64 bits)
  val avl_waitrequest_n,avl_readdatavalid=in Bool();val avl_readdata=in Bits(512 bits)
 }
 noIoPrefix();addRTLPath(path);addRTLPath(vendor)
}
class ReplayBridgePort extends Bundle {
 val afi_clk=in Bool();val waitrequest_n,readdatavalid=in Bool();val readdata=in Bits(512 bits)
 val read,write,beginbursttransfer=out Bool();val address=out UInt(26 bits)
 val burstcount=out UInt(5 bits);val writedata=out Bits(512 bits);val byteenable=out Bits(64 bits)
 val ready,idle,fault=out Bool()
}
object ReplayBridge {
 def attach(s:SocDemo,root:String,response:Boolean):ReplayBridgePort={
  s.mem.logic.get
  val bus=s.mem.node.bus.get;require(!bus.p.withBCE && bus.p.dataWidth==64 && bus.p.sourceWidth<=4)
  bus.setAsDirectionLess()
  val p=new ReplayBridgePort; p.setName("replayBridge")
  val b=new ReplayBridgeBlackBox(root+"/../bridge/"+(if(response)"B_response_handoff.sv"else"bridge.sv"),root+"/../bridge/vendor/altera_mf.v")
  b.io.cpu_clk:=s.clockDomain.readClockWire;b.io.reset:=s.clockDomain.readResetWire;b.io.afi_clk:=p.afi_clk
  b.io.cal_init:= !b.io.reset;b.io.cal_success:= !b.io.reset;b.io.afi_reset_n:= !b.io.reset;b.io.cal_fail:=False;b.io.stop_req:=False
  b.io.a_valid:=bus.a.valid;bus.a.ready:=b.io.a_ready
  b.io.a_opcode:=bus.a.opcode.asBits;b.io.a_param:=bus.a.param.asBits.resized;b.io.a_size:=bus.a.size.asBits.resized
  b.io.a_source:=bus.a.source.asBits.resized;b.io.a_address:=bus.a.address.asBits.resized
  b.io.a_mask:=bus.a.mask;b.io.a_data:=bus.a.data;b.io.a_corrupt:=bus.a.corrupt
  bus.d.valid:=b.io.d_valid;b.io.d_ready:=bus.d.ready
  bus.d.opcode.assignFromBits(b.io.d_opcode);bus.d.param.assignFromBits(b.io.d_param.resized)
  bus.d.size:=b.io.d_size.asUInt.resized;bus.d.source:=b.io.d_source.asUInt.resized
  bus.d.data:=b.io.d_data;bus.d.denied:=b.io.d_denied;bus.d.corrupt:=b.io.d_corrupt
  if(bus.d.sink!=null)bus.d.sink:=0
  p.read:=b.io.avl_read;p.write:=b.io.avl_write;p.beginbursttransfer:=b.io.avl_beginbursttransfer
  p.address:=b.io.avl_address;p.burstcount:=b.io.avl_burstcount;p.writedata:=b.io.avl_writedata;p.byteenable:=b.io.avl_byteenable
  b.io.avl_waitrequest_n:=p.waitrequest_n;b.io.avl_readdatavalid:=p.readdatavalid;b.io.avl_readdata:=p.readdata
  p.ready:=b.io.ready_status;p.idle:=b.io.idle;p.fault:=b.io.fault
  p
 }
 def serve(p:ReplayBridgePort,mem:SparseMemory,output:String):Unit={
  // CPU period200, AFI110 => exact110:200 frequency ratio. Memory is byte-real;
  // only controller read latency is synthetic20AFI cycles, no DDR timing model.
  p.waitrequest_n #= true;p.readdatavalid #= false;p.readdata #= 0
  val cd=ClockDomain(p.afi_clk);var tick=0L;var reads=0L;var writes=0L;var returned=0L;var maxPending=0
  val pending=mutable.Queue[(Long,BigInt)]()
  cd.onSamplings{
   tick+=1
   if(p.read.toBoolean || p.write.toBoolean){
    assert(!(p.read.toBoolean && p.write.toBoolean));assert(p.burstcount.toInt==1)
    val addr=p.address.toLong*64L
    assert(addr>=0 && addr<0x80000000L,"bridge address outside physical DRAM window")
    if(p.read.toBoolean){val bytes=mem.readBytes(addr,64);val data=bytes.zipWithIndex.foldLeft(BigInt(0)){case(v,(b,i))=>v|(BigInt(b&255)<<(i*8))};pending.enqueue((tick+19,data));reads+=1}
    if(p.write.toBoolean){val data=p.writedata.toBigInt;val mask=p.byteenable.toBigInt;for(i<-0 until 64 if mask.testBit(i))mem.write(addr+i,((data>>(i*8))&255).toByte);writes+=1}
   }
   maxPending=maxPending.max(pending.size);assert(pending.size<=8,"bridge exceeded actual eight ordered read credits")
   assert(!p.fault.toBoolean,"actual bridge stickyfault")
  }
  // Drive each return on falling AFI edge, hold across the next accepting edge.
  fork{while(true){cd.waitFallingEdge();if(pending.nonEmpty && pending.front._1<=tick){p.readdata #= pending.dequeue()._2;p.readdatavalid #= true;returned+=1}else p.readdatavalid #= false}}
  cd.forkStimulus(110)
  onSimEnd{val f=new PrintWriter(output+"/production-bridge.tsv");f.println("synthetic_read_latency_afi_cycles\t20\ncpu_period_units\t200\nafi_period_units\t110");f.println(s"avalon_reads\t$reads\navalon_writes\t$writes\nreturned_lines\t$returned\nmax_pending_reads\t$maxPending");f.close()}
 }
}

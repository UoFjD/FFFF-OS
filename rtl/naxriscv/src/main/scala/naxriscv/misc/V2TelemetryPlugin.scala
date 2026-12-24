// SPDX-License-Identifier: MIT
package naxriscv.misc

import naxriscv.{Frontend,ROB}
import naxriscv.Global._
import naxriscv.interfaces.{CommitService,RobService,ScheduleReason}
import naxriscv.fetch.FetchCachePlugin
import naxriscv.lsu.DataCachePlugin
import naxriscv.lsu2.Lsu2Plugin
import naxriscv.frontend.{DispatchPlugin,FrontendPlugin}
import naxriscv.prediction.{BtbPlugin,DecoderPredictionPlugin,BranchContextPlugin}
import naxriscv.execute.BranchPlugin
import naxriscv.utilities.Plugin
import spinal.core._
import spinal.lib._

// Registered observation only. No consumer/control signal enters the CPU.
class V2TelemetryPlugin extends Plugin {
  val io = create early new Area {
    val delta = out Bits(2048 bits)
    delta.setName("telemetry_delta").addAttribute(Verilator.public)
  }
  val setup = create early new Area {
    val rob=getService[RobService]
    rob.retain()
  }
  val logic = create late new Area {
    val commit=getService[CommitService].onCommit()
    val schedule=getService[CommitService].reschedulingPort(onCommit=true)
    val nativeCommit=getService[CommitPlugin]
    val priv=getService[PrivilegedPlugin]
    val instructions=setup.rob.readAsync(Frontend.MICRO_OP,Frontend.DISPATCH_COUNT,commit.robId)
    require(COMMIT_COUNT.get==Frontend.DISPATCH_COUNT)
    val branchCount=CountOne((0 until COMMIT_COUNT).map { i =>
      val opcode=instructions(i)(6 downto 0)
      commit.mask(i) && (opcode===B(0x63,7 bits) || opcode===B(0x6f,7 bits) || opcode===B(0x67,7 bits))
    })
    val window=(nativeCommit.logic.ptr.alloc-nativeCommit.logic.ptr.free).resize(7)
    val observations=Vec.fill(128)(UInt(16 bits))
    val mapped=(1 until 11).toSet ++ Set(44,45,46,47,48,49,50) ++ (24 until 36) ++ (51 until 63) ++ (64 until 82) ++ (11 until 24) ++ (36 until 44) ++ (88 until 96)
    for(i<-0 until 128 if !mapped(i)) observations(i):=0
    observations(1):=CountOne(commit.mask).resized
    observations(2):=branchCount.resized
    observations(3):=U(schedule.valid && schedule.reason===ScheduleReason.BRANCH).resized
    observations(4):=U(priv.logic.fsm.trap.fire && !priv.logic.fsm.trap.interrupt).resized
    observations(5):=U(priv.logic.fsm.trap.fire && priv.logic.fsm.trap.interrupt).resized
    observations(44):=window.resized
    observations(45):=window.resized
    observations(46):=U(window===ROB.SIZE.get).resized
    observations(47):=1
    observations(48):=U(getService[FetchCachePlugin].logic.refill.fire).resized
    observations(49):=U(getService[DataCachePlugin].logic.cache.io.refillEvent).resized
    observations(50):=U(getService[DataCachePlugin].logic.cache.io.writebackEvent).resized
    val lsu=getService[Lsu2Plugin]
    val cache=getService[DataCachePlugin].logic.cache
    observations(6):=U(getService[FetchCachePlugin].logic.readStage.isFireing).resized
    observations(7):=U(getService[FetchCachePlugin].logic.refill.start.valid &&
      !getService[FetchCachePlugin].logic.refill.valid).resized
    observations(8):=U(cache.io.load.cmd.fire).resized
    observations(9):=U(cache.io.store.cmd.fire && !cache.io.store.cmd.io &&
      !cache.io.store.cmd.flush && !cache.io.store.cmd.prefetch).resized
    observations(10):=U(cache.io.refillEvent && cache.refill.push.data.pull()).resized
    val issueUsage:Bits=getService[DispatchPlugin].logic.queue.io.usage
    val issueRunning:Bool=getService[DispatchPlugin].logic.queue.running.pull()
    require(lsu.lqSize==16 && lsu.sqSize==16 && getService[DispatchPlugin].slotCount==32)
    require(cache.p.refillCount==4 && cache.p.writebackCount==4)
    def occupancy(base:Int, count:UInt, capacity:Int):Unit={
      observations(base):=count.resized
      observations(base+1):=count.resized
      observations(base+2):=U(count===capacity).resized
      observations(base+3):=1
    }
    occupancy(24,CountOne(lsu.logic.lq.regs.map(_.valid)),lsu.lqSize)
    occupancy(28,CountOne(lsu.logic.sq.regs.map(_.valid)),lsu.sqSize)
    occupancy(32,lsu.logic.sq.ptr.alloc-lsu.logic.sq.ptr.free,lsu.sqSize)
    // Pull exposes output observations across the existing child boundary.
    occupancy(51,CountOne(cache.refill.slots.map(_.valid.pull())),cache.p.refillCount)
    occupancy(55,CountOne(cache.writeback.slots.map(_.valid.pull())),cache.p.writebackCount)
    occupancy(59,CountOne(issueUsage & B(32 bits,default -> issueRunning)),32)
    // A partition of the retirement boundary, not a causal pipeline model.
    // Read the already-owned commit row; the first active uncommitted lane
    // determines the blocking head, independently of the retirement mask.
    val headOh=OHMasking.first(nativeCommit.logic.commit.active & nativeCommit.logic.commit.mask)
    val headPending = !nativeCommit.logic.ptr.empty && headOh.orR &&
      !(headOh & nativeCommit.logic.ptr.robLineMaskRsp).orR
    val headMemory=(0 until COMMIT_COUNT).map {i =>
      val op=instructions(i)(6 downto 0)
      headOh(i) && (op===B(0x03,7 bits) || op===B(0x07,7 bits) ||
        op===B(0x23,7 bits) || op===B(0x27,7 bits) || op===B(0x2f,7 bits))
    }.orR
    val progress=Bits(6 bits);progress:=0
    when(commit.mask.orR){progress(0):=True}
      .elsewhen(nativeCommit.logic.reschedule.valid){progress(1):=True}
      .elsewhen(nativeCommit.logic.ptr.empty){progress(2):=True}
      .elsewhen(headPending && headMemory){progress(3):=True}
      .elsewhen(headPending){progress(4):=True}
      .otherwise{progress(5):=True}
    for(i<-0 until 6) observations(64+i):=U(progress(i)).resized
    val issueFires:Seq[Bool]=getService[DispatchPlugin].logic.queue.io.schedules.map(_.fire)
    val issueBlocked:Seq[Bool]=getService[DispatchPlugin].logic.queue.io.schedules.map(p=>p.valid && !p.ready)
    observations(70):=CountOne(issueFires).resized
    observations(71):=U(issueFires.orR).resized
    observations(72):=CountOne(issueBlocked).resized
    // Retired custom TSO producers: reserved IDs, capability bits cleared.
    observations(73):=0
    observations(74):=0
    // Allocation -> actual final refill response. Loaded ACK/guard lifetime
    // is excluded. Saturation is exported, never silently called exact.
    val serviceAges=Vec.fill(4)(Reg(UInt(16 bits)) init(0))
    val pending=cache.refill.slots.map(s=>s.valid.pull() && !s.loaded.pull())
    for(i<-0 until 4){
      when(pending(i) && serviceAges(i)=/=65535){serviceAges(i):=serviceAges(i)+1}
      when(cache.refill.push.valid.pull() && cache.refill.free.pull()(i)){serviceAges(i):=1}
    }
    val completion=cache.refill.read.fire.pull()
    val completedAge=serviceAges(cache.io.mem.read.rsp.id.pull())
    observations(75):=Mux(completion,completedAge,U(0,16 bits))
    observations(76):=U(completion).resized
    observations(77):=Mux(completion,completedAge,U(0,16 bits))
    observations(78):=U(completion && completedAge===65535).resized
    observations(79):=CountOne(pending).resized
    observations(80):=U(cache.io.mem.probe.cmd.valid.pull()).resized
    observations(81):=U(cache.io.mem.probe.rsp.valid.pull() &&
      !cache.io.mem.probe.rsp.redo.pull() && cache.io.mem.probe.rsp.writeback.pull()).resized
    // V2 read-only attribution. Events are execution/fetch-stage observations, not causal partitions.
    val ic=getService[FetchCachePlugin]
    val front=getService[FrontendPlugin]
    val btb=getService[BtbPlugin]
    val dec=getService[DecoderPredictionPlugin]
    val bc=getService[BranchContextPlugin]
    observations(11):=U(ic.logic.readStage.isValid && !ic.logic.readStage.isReady).resized
    observations(12):=U(ic.logic.refill.valid).resized
    observations(13):=U(!front.pipeline.decoded.isValid).resized
    observations(14):=U(front.pipeline.serialized.isFireing).resized
    observations(15):=U(front.pipeline.allocated.isValid && !front.pipeline.allocated.isReady).resized
    observations(16):=U(btb.logic.hitCalc.stage.isFireing).resized
    observations(17):=U(btb.logic.hitCalc.stage.isFireing && btb.logic.hitCalc.stage(btb.logic.HIT)).resized
    observations(18):=U(btb.setup.btbJump.valid).resized
    observations(19):=U(dec.setup.decodeJump.valid && dec.logic.applyStage.isReady).resized
    val branches=framework.plugins.collect{case b:BranchPlugin=>b}
    val resolved=branches.map(b=>b.logic.get.eu.getExecute(b.branchAt).isFireing && b.logic.get.eu.getExecute(b.branchAt)(b.SEL))
    observations(20):=CountOne(resolved).resized
    observations(21):=CountOne(branches.zip(resolved).map{case(b,v)=> v && b.logic.get.eu.getExecute(b.branchAt)(BranchPlugin.MISSPREDICTED) && b.logic.get.eu.getExecute(b.branchAt)(BranchPlugin.BRANCH_CTRL)===BranchPlugin.BranchCtrlEnum.B}).resized
    observations(22):=CountOne(branches.zip(resolved).map{case(b,v)=> v && b.logic.get.eu.getExecute(b.branchAt)(BranchPlugin.MISSPREDICTED) && b.logic.get.eu.getExecute(b.branchAt)(BranchPlugin.BRANCH_CTRL)===BranchPlugin.BranchCtrlEnum.JALR}).resized
    observations(23):=CountOne(branches.zip(resolved).map{case(b,v)=> v && b.logic.get.eu.getExecute(b.branchAt)(BranchPlugin.MISSPREDICTED) && b.logic.get.eu.getExecute(b.branchAt)(BranchPlugin.BRANCH_CTRL)===BranchPlugin.BranchCtrlEnum.JAL}).resized
    observations(36):=U(cache.io.load.rsp.valid && cache.io.load.rsp.redo).resized
    observations(37):=U(cache.io.store.rsp.valid && cache.io.store.rsp.redo).resized
    observations(38):=U(lsu.logic.lq.reservation.kill).resized
    observations(39):=U(cache.io.tagEvent).resized
    observations(40):=U(bc.logic.ptr.occupancy > bc.branchCount-Frontend.DISPATCH_COUNT).resized
    observations(41):=CountOne(branches.zip(resolved).map{case(b,v)=>v && b.logic.get.eu.getExecute(b.branchAt)(BranchPlugin.BRANCH_CTRL)===BranchPlugin.BranchCtrlEnum.B}).resized
    observations(42):=CountOne(branches.zip(resolved).map{case(b,v)=>v && b.logic.get.eu.getExecute(b.branchAt)(BranchPlugin.BRANCH_CTRL)===BranchPlugin.BranchCtrlEnum.JALR}).resized
    observations(43):=CountOne(branches.zip(resolved).map{case(b,v)=>v && b.logic.get.eu.getExecute(b.branchAt)(BranchPlugin.BRANCH_CTRL)===BranchPlugin.BranchCtrlEnum.JAL}).resized
    observations(88):=CountOne((0 until Frontend.DECODE_COUNT).map(i=>dec.logic.applyStage.isFireing && dec.logic.applyStage(dec.logic.k.RAS_POP,i) && dec.logic.applyStage(Frontend.DECODED_MASK,i))).resized
    observations(89):=CountOne((0 until Frontend.DECODE_COUNT).map(i=>dec.logic.applyStage.isFireing && dec.logic.applyStage(dec.logic.k.RAS_POP,i) && dec.logic.applyStage(dec.logic.k.BAD_RET_PC,i) && dec.logic.applyStage(Frontend.DECODED_MASK,i))).resized
    for(i<-90 until 96)observations(i):=0
    val captured=RegNext(observations.asBits) init(0)
    val output=Vec.fill(128)(Bits(16 bits))
    // Bank clocks count every non-reset edge. Occupancy samples become valid
    // after the observation pipeline's first edge.
    for(i<-0 until 128) output(i):=(if(i==0) B(1,16 bits) else captured(i*16,16 bits))
    io.delta:=output.asBits
    setup.rob.release()
  }
}


// SPDX-FileCopyrightText: 2023 "Everybody"
//
// SPDX-License-Identifier: MIT

package naxriscv.misc

import naxriscv.Global._
import naxriscv.execute.CsrAccessPlugin
import naxriscv.interfaces.{CommitService, CsrListFilter, CsrRamService, LockedImpl, PerformanceCounterService, ScheduleReason}
import naxriscv.riscv.CSR
import spinal.core._
import spinal.lib._
import naxriscv.utilities.{Plugin, Service}
import spinal.lib.fsm._

import scala.collection.mutable.ArrayBuffer


class PerformanceCounterPlugin(var additionalCounterCount : Int,
                               var bufferWidth : Int = 7,
                               var withCounterControls : Boolean = false) extends Plugin with PerformanceCounterService{
  def counterCount = 2 + (if(additionalCounterCount != 0) additionalCounterCount + 1 else 0)

  case class Spec(id : Int, event : Bool)
  val specs = ArrayBuffer[Spec]()
  override def createEventPort(id: Int) = specs.addRet(Spec(id, Bool())).event

  val setup = create early new Area{
    val csr = getService[CsrAccessPlugin]
    val ram = getService[CsrRamPlugin]
    val priv = getService[PrivilegedPlugin]
    csr.retain()

    val withHigh = XLEN.get == 32
    val readPort = ram.ramReadPort(CsrRamService.priority.COUNTER)
    val writePort = ram.ramWritePort(CsrRamService.priority.COUNTER)
    val allocation = ram.ramAllocate(entries = counterCount*(if(withHigh) 2 else 1))
  }

  val logic = create late new Area{
    lock.await()
    val s = setup.get
    import s._

    val reschedule = getService[CommitService].reschedulingPort(onCommit = true)
    val branchMissEvent = createEventPort(PerformanceCounterService.BRANCH_MISS)
    branchMissEvent := RegNext(reschedule.valid && reschedule.reason === ScheduleReason.BRANCH) init(False)


    val csrList = ArrayBuffer[Int]()
    csrList ++= List(CSR.MCYCLE, CSR.MINSTRET)
    csrList ++= CSR.MHPMCOUNTER3 until CSR.MHPMCOUNTER3 + additionalCounterCount
    if(withHigh) csrList ++= csrList.map(_ + 0x80)
    if(priv.implementUser)  csrList ++= csrList.map(_ + CSR.UCYCLE - CSR.MCYCLE)
    val csrFilter = CsrListFilter(csrList.toList)

    if(priv.implementSupervisor) csr.allowCsr(CSR.SCOUNTEREN)
    csr.allowCsr(CSR.MCOUNTEREN)
    csr.allowCsr(CsrListFilter((3 to 31).flatMap(e => List(e + 0xB00, e + 0x320) ++ withHigh.option(e + 0xB80))))

    // FFFF target: native CSR RAM/buffers remain, control only increment/access.
    val controls = withCounterControls generate new Area {
      val implemented = List(0, 2) ++ (3 until 3 + additionalCounterCount)
      val inhibitMask = implemented.map(BigInt(1) << _).foldLeft(BigInt(0))(_ | _)
      val accessMask = inhibitMask | (if(priv.p.withRdTime) BigInt(2) else BigInt(0))
      val mcounteren = Reg(Bits(32 bits)) init(0)
      val scounteren = priv.implementSupervisor generate Reg(Bits(32 bits)) init(0)
      val inhibit = Reg(Bits(32 bits)) init(0)
      csr.read(mcounteren, CSR.MCOUNTEREN)
      csr.onWrite(CSR.MCOUNTEREN, true) { mcounteren := csr.onWriteBits(0, 32 bits) & B(accessMask, 32 bits) }
      if(priv.implementSupervisor) {
        csr.read(scounteren, CSR.SCOUNTEREN)
        csr.onWrite(CSR.SCOUNTEREN, true) { scounteren := csr.onWriteBits(0, 32 bits) & B(accessMask, 32 bits) }
      }
      csr.read(inhibit, 0x320) // mcountinhibit; native pin lacks a named constant.
      val inhibitRetired = Reg(Bits(32 bits)) init(0)
      val inhibitPending = RegInit(False)
      val inhibitOwner = Reg(naxriscv.ROB.ID())
      val counterWritePending = RegInit(False)
      val counterWriteIndex = Reg(UInt(log2Up(counterCount) bits))
      val counterWriteLow = Reg(UInt((bufferWidth-1) bits))
      val selectorPending = RegInit(False)
      val selectorIndex = Reg(UInt(log2Up(additionalCounterCount max 2) bits))
      val retirement = getService[CommitService].onCommit()
      val ownerCommits = (0 until COMMIT_COUNT).map(i =>
        retirement.mask(i) && (retirement.robId + i).resized === inhibitOwner).orR
      csr.onWrite(0x320, true) {
        inhibit := csr.onWriteBits(0, 32 bits) & B(inhibitMask, 32 bits)
        inhibitOwner := csr.setup.eu.getExecute(csr.euWritebackAt)(naxriscv.ROB.ID)
        inhibitPending := True
      }
      // Native CSR fences exclude younger retirement on the owner's edge.
      // The owner itself uses the old inhibitRetired value.
      when(inhibitPending && ownerCommits) {
        inhibitRetired := inhibit
        inhibitPending := False
      }
      when(selectorPending && ownerCommits) { selectorPending := False }
      when(reschedule.valid) {
        inhibitPending := False
        selectorPending := False
        counterWritePending := False
      }
      val shadow = (csr.onDecodeAddress & 0xFE0) === 0xC00 ||
        Bool(withHigh) && (csr.onDecodeAddress & 0xFE0) === 0xC80
      val index = csr.onDecodeAddress(0, 5 bits)
      when(csr.onDecodeRead && shadow && priv.getPrivilege() =/= 3) {
        when(!mcounteren(index)) { csr.onDecodeTrap() }
        if(priv.implementSupervisor) when(priv.getPrivilege() === 0 && !scounteren(index)) { csr.onDecodeTrap() }
      }
      // Architecturally present but unimplemented counters/selectors are hard zero.
      val absent = (3 + additionalCounterCount) to 31
      def zeroCsrs(name : String, addresses : Seq[Int]) : Unit = {
        val filter = CsrListFilter(addresses)
        filter.setName(name)
        csr.read(U(0, XLEN bits), filter)
      }
      zeroCsrs("FFFF_HPM_ABSENT_M", absent.flatMap(id => List(0xB00 + id, 0x320 + id)))
      if(priv.implementUser) zeroCsrs("FFFF_HPM_ABSENT_U", absent.map(0xC00 + _))
      if(withHigh) {
        zeroCsrs("FFFF_HPM_ABSENT_MH", absent.map(0xB80 + _))
        if(priv.implementUser) zeroCsrs("FFFF_HPM_ABSENT_UH", absent.map(0xC80 + _))
      }
    }
    def counterEnabled(id : Int) = if(withCounterControls) !controls.inhibitRetired(id) else True

    val commitMask = getService[CommitService].onCommit().mask
    val commitCount = CountOne(commitMask)
    val ignoreNextCommit = RegInit(False)
    when(ignoreNextCommit){
      commitCount := 0
      ignoreNextCommit clearWhen(commitMask.orR)
    }

    val events = new Area {
      val selWidth = log2Up((specs.map(_.id) :+ 0).max + 1)
      val grouped = specs.groupByLinked(_.id)
      val sums = grouped.map{ case (id, specs) => id -> CountOne(specs.map(_.event)) }
    }


    val counters = for(id <- 0 until counterCount) yield new Area{
      val dummy = id == 1
      val value = if(dummy) U(0, bufferWidth bits) else Reg(UInt(bufferWidth bits)).init(0)
      val needFlush = value.msb

      id match {
        case 0 =>
          setPartialName("cycle")
          value := value + U(counterEnabled(0))
        case 1 =>
          setPartialName("time")
        case 2 =>
          setPartialName("instret")
          value := value + RegNext(commitCount.andMask(counterEnabled(2))).init(0)
        case _ =>
          setPartialName(s"mhpmcounter$id")
      }
    }

    val hpm = for(id <- 3 until 3+additionalCounterCount) yield new Area{
      setPartialName(id.toString)
      val counter = counters(id)
      val eventId = Reg(UInt(events.selWidth bits)) init(0)
      val eventIdRetired = withCounterControls generate { Reg(UInt(events.selWidth bits)) init(0) }
      val selectedEvent = if(withCounterControls) eventIdRetired else eventId
      val incr    = if(events.sums.isEmpty) U(0) else events.sums.map(e => e._2.andMask(selectedEvent === e._1)).toList.reduceBalancedTree(_ | _)
      counter.value := counter.value + incr.andMask(counterEnabled(id))
      if(withCounterControls) {
        csr.read(eventId, CSR.MHPMEVENT0 + id)
        csr.onWrite(CSR.MHPMEVENT0 + id, true) {
          eventId := 0
          for(event <- events.sums.keys) when(csr.onWriteBits.asUInt === event) { eventId := event }
          // Native CSR older/younger fences allow a single pending owner.
          controls.inhibitOwner := csr.setup.eu.getExecute(csr.euWritebackAt)(naxriscv.ROB.ID)
          controls.selectorIndex := id - 3
          controls.selectorPending := True
        }
        when(controls.selectorPending && controls.ownerCommits && controls.selectorIndex === id - 3) {
          eventIdRetired := eventId
        }
      } else {
        csr.readWrite(eventId, CSR.MHPMEVENT0 + id)
      }
    }


    val fsm = new StateMachine{
      val IDLE, READ_LOW, CALC, WRITE_LOW = new State
      val READ_HIGH, WRITE_HIGH = withHigh generate new State
      val CSR_WRITE, CSR_WRITE_COMPLETION = new State
      setEntry(IDLE)

      val csrReadCmd, flusherCmd = Stream(new Bundle {
        val address = UInt(log2Up(counterCount) bits)
      })
      val csrWriteCmd = Stream(new Bundle {
        val address = UInt(log2Up(counterCount) bits)
        val high = withHigh generate Bool()
      })
      List(csrReadCmd, flusherCmd, csrWriteCmd).foreach(_.ready := False)

      val cmd = new Area {
        val flusher = Reg(Bool())
        val address = Reg(UInt(log2Up(counterCount) bits))
      }

      readPort.valid := False
      readPort.address := allocation.getAddress(cmd.address.resized)

      writePort.valid := False
      writePort.address := allocation.getAddress(cmd.address.resized)
      writePort.data.assignDontCare()

      val done = RegInit(False)
      val resultCsr = Reg(UInt(64 bits))
      val result = Reg(UInt(64 bits))
      val ramReaded = Reg(UInt(64 bits))
      val counterReaded = Reg(UInt(bufferWidth bits))

      val calc = (ramReaded(ramReaded.high downto bufferWidth-1) + U(counterReaded.msb)) @@ counterReaded.resize(bufferWidth-1)

      IDLE whenIsActive{
        when(flusherCmd.valid){
          cmd.flusher := True
          cmd.address := flusherCmd.address
          flusherCmd.ready := True
          goto(READ_LOW)
        } elsewhen(csrReadCmd.valid){
          cmd.flusher := False
          cmd.address := csrReadCmd.address
          csrReadCmd.ready := True
          done := False
          goto(READ_LOW)
        } elsewhen(csrWriteCmd.valid){
          goto(CSR_WRITE)
        }
      }

      CSR_WRITE whenIsActive {
        writePort.valid := True
        writePort.address := allocation.getAddress(csrWriteCmd.address.resized)
        if(withHigh) writePort.address(log2Up(counterCount)) := csrWriteCmd.high
        writePort.data := csr.onWriteBits
        if(withCounterControls) {
          // This native RAM write cannot be observed by a younger CSR until
          // the fenced writer retires. Preserve old buffer until that edge.
          when(writePort.ready) {
            controls.counterWritePending := True
            controls.counterWriteIndex := csrWriteCmd.address
            controls.counterWriteLow := csr.onWriteBits.asUInt.resized
            controls.inhibitOwner := csr.setup.eu.getExecute(csr.euWritebackAt)(naxriscv.ROB.ID)
          }
        } else {
        when(if(withHigh) !csrWriteCmd.high else True) {
          whenIndexed(counters, csrWriteCmd.address) { slot =>
            if(!slot.dummy) {
              slot.value := csr.onWriteBits.asUInt.resized
              slot.value.msb := False
            }
          }
        }
        }
        ignoreNextCommit setWhen(csrWriteCmd.address === 2) // && (if(withHigh) !csrWriteCmd.high else True)
        when(writePort.ready){
          goto(CSR_WRITE_COMPLETION)
        }
      }

      CSR_WRITE_COMPLETION whenIsActive {
        csrWriteCmd.ready := True
        goto(IDLE)
      }

      READ_LOW.whenIsActive{
        readPort.valid := True
        ramReaded(0, XLEN bits) := U(readPort.data)
        counterReaded := counters.map(_.value).read(cmd.address.resized)
        when(readPort.ready) {
          if(withHigh) goto(READ_HIGH) else goto(CALC)
        }
      }

      if(withHigh) READ_HIGH.whenIsActive{
        readPort.valid := True
        readPort.address(log2Up(counterCount)) := True

        ramReaded(XLEN, XLEN bits) := U(readPort.data)
        when(readPort.ready) {
          goto(CALC)
        }
      }

      CALC.whenIsActive{
        result := calc
        when(counterReaded.msb){
          whenIndexed(counters, cmd.address)(_.value.msb := False)
        }
        when(cmd.flusher) {
          goto(WRITE_LOW)
        } otherwise {
          resultCsr := calc
          done := True
          goto(IDLE)
        }
      }

      WRITE_LOW whenIsActive{
        writePort.valid := True
        writePort.data := B(result).resized
        when(writePort.ready) {
          if(withHigh) goto(WRITE_HIGH) else goto(IDLE)
        }
      }


      if(withHigh) WRITE_HIGH whenIsActive{
        writePort.valid := True
        writePort.address(log2Up(counterCount)) := True
        writePort.data := B(result >> 32)
        when(writePort.ready) {
          goto(IDLE)
        }
      }
    }

    if(withCounterControls) {
      require(!withHigh, "FFFF committed buffered writes currently require RV64")
      when(controls.counterWritePending && controls.ownerCommits) {
        whenIndexed(counters, controls.counterWriteIndex) { slot =>
          if(!slot.dummy) slot.value := controls.counterWriteLow.resized
        }
        controls.counterWritePending := False
      }
    }

    val flusher = new Area{
      val hits = B(counters.zipWithIndex.map { case (slot, id) =>
        slot.needFlush && (if(withCounterControls)
          !(controls.counterWritePending && controls.counterWriteIndex === id) else True)
      })
      val hit = hits.orR
      val oh = OHMasking.first(hits)
      val sel = OHToUInt(oh)

      fsm.flusherCmd.valid := hit
      fsm.flusherCmd.address := sel
    }

    val csrRead = new Area {
      val fired = RegInit(False) setWhen(fsm.csrReadCmd.fire)
      val requested = csr.isReading(csrFilter)
      fsm.csrReadCmd.valid := requested && !fired
      fsm.csrReadCmd.address := csr.onReadAddress(0, log2Up(counterCount) bits)
      if(withHigh)
        csr.read(fsm.resultCsr.subdivideIn(2 slices).read(csr.onReadAddress(7).asUInt), csrFilter)
      else
        csr.read(fsm.resultCsr, csrFilter)

      when(requested){
        when(!fired || !fsm.done){
          csr.onReadHalt()
        }
      }
      when(csr.onReadMovingOff){
        fired := False
      }
    }

    val csrWrite = new Area{
      val fired = RegInit(False) setWhen(fsm.csrWriteCmd.fire)
      fsm.csrWriteCmd.address := csr.onWriteAddress(0, log2Up(counterCount) bits)
      if(withHigh) fsm.csrWriteCmd.high := csr.onWriteAddress(7)
      fsm.csrWriteCmd.valid := False

      if(priv.implementUser) when(csr.onDecodeWrite && (csr.onDecodeAddress & 0xF60) === CSR.UCYCLE){
        csr.onDecodeTrap()
      }

      csr.onWrite(csrFilter, false){
        when(!fired){
          fsm.csrWriteCmd.valid := True
          when(!fsm.csrWriteCmd.ready){
            csr.onWriteHalt()
          }
        }
      }
      when(csr.onWriteMovingOff){
        fired := False
      }
    }
    csr.release()
  }
}
